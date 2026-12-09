//! The FMTL/1 timeline-bundle codec (fm-oee, §10.7 —
//! `docs/FMNT1_TIMELINE_BUNDLE.md`, the pinned contract).
//!
//! [`export_timeline_bundle`] consumes an authored [`Timeline`], drives it
//! through the ordinary segment drivers ([`play_segment`] /
//! [`wait_segment`] — the same primitives [`Timeline::render`] composes,
//! never a second engine), and serializes the result as one canonical
//! FMTL/1 document: the engine identity string, the fps, the nested
//! FMNA/5 [`fmn_anim::TimelinePlan`], and one entry per segment. Pure segments
//! the exporter can *prove* reconstructible export as kind 0 (begin/end stage
//! snapshots plus the path/rate catalog tags); everything else exports as kind
//! 1 (one verbatim snapshot per frame).
//!
//! **The export-time proof is the contract's load-bearing rule.** A pure
//! play segment is nominated for kind 0 only when its whole normalized-alpha
//! pipeline collapses to the player's single-alpha law (no `time_span`,
//! zero lag, one shared catalog rate function, group run time equal to
//! every member's own). Nomination is never enough: the writer then
//! reconstructs EVERY frame of the segment through
//! [`fmn_anim::interpolate_between`] — the player's exact law, applied to
//! the snapshots round-tripped through their canonical bytes, so the proof
//! sees exactly what a player will decode — and requires bit-identity with
//! the engine's own emitted frame over the complete rooted render state
//! (record schemas and columns, placements, typed trackers, all uniforms,
//! shape hints, renderer programs, image resources and exact family edges),
//! compared after the container's float canonicalization. The contract demands one
//! mid-segment frame; proving every frame is strictly stronger and costs
//! only export time. Any mismatch, and the segment falls back to kind 1.
//! Never guessed.
//!
//! **Engine identity.** The recorded `engine_version` is
//! [`EngineIdentity::certified`]'s closure string followed by the shared
//! animation reconstruction-law version. A rasterizer version alone cannot
//! identify changes to parameter interpolation or affine motion. Legacy
//! renderer-only identities are refused: re-export their source timelines.
//! The bundle's content is front-end
//! state, and the front end's arithmetic IS the certified scalar
//! definition on every build tier (the SIMD lerp kernels are lane-for-lane
//! identical to it, by test), so the certified identity is the one string
//! a wasm player on any build can meaningfully refuse on.
//!
//! Determinism: fixed field order, canonical floats, no timestamps, no
//! host paths, no map iteration — two exports of the same scene run
//! produce identical bytes (locked by test).

use fmn_anim::bundle::{bundle_sub_alpha, interpolate_between, path_from_tag};
use fmn_anim::frame::{FramePacket, play_segment, wait_segment};
use fmn_anim::purity::SegmentReport;
use fmn_anim::timeline::{Label, PlannedSegment, Step, Timeline, TimelinePlan};
use fmn_anim::{AnimError, PathFunc, RateFunc, RationalFrameClock, rate_from_tag, rate_tag};
use fmn_core::rng::RngRoot;
use fmn_core::types::{canonicalize_f32, canonicalize_f64};
use fmn_hash::SerialError;
use fmn_hash::serial::{Limits, Reader, Schema, UnknownPolicy, Writer};
use fmn_mobject::persist::PersistError;
use fmn_mobject::{Snapshot, Stage};
use fmn_render::engine::EngineIdentity;

mod audio;
pub use audio::{
    BundleSoundtrack, SOUNDTRACK_TIMELINE_BUNDLE_SCHEMA, SURROUND_TIMELINE_BUNDLE_SCHEMA,
    attach_bundle_soundtrack,
};

mod camera;
pub use camera::CAMERA_TIMELINE_BUNDLE_SCHEMA;

pub(crate) mod compact;

mod shared;
pub use shared::{SharedTimelineBundle, TimelineFrameCache, TimelineFrameJob};

/// The canonical container schema for an FMTL/1 timeline bundle — the
/// §6.7 registration for the timeline-bundle format family, id 1.
pub const TIMELINE_BUNDLE_SCHEMA: Schema = Schema::new(*b"FMTL", 1, 0, 0);

/// Losslessly compact recorded pictures, with an explicit optional camera track.
/// Compact storage preserves captured bytes; it does not infer animation purity.
pub const COMPACT_TIMELINE_BUNDLE_SCHEMA: Schema = Schema::new(*b"FMTL", 1, 0, 3);

/// Maximum bytes accepted by the production FMTL/1 reader.
pub const DEFAULT_MAX_BUNDLE_BYTES: usize = Limits::DEFAULT.max_total;

/// Default whole-export work ceiling. One million frames is more than nine
/// hours at 30 fps, while remaining a finite bound the exporter can reject
/// from the compiled plan before it advances the scene.
pub const DEFAULT_MAX_BUNDLE_EXPORT_FRAMES: u64 = 1_000_000;

/// Resource limits for one timeline-bundle export.
///
/// `max_frames` bounds semantic frame work. `max_capture_bytes` bounds the
/// cumulative destination tables and canonical snapshot bytes materialized
/// while capturing and proving segments. Charging is cumulative even when a
/// pure segment later releases its proof frames, so it bounds both peak
/// retained memory and total snapshot-serialization work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BundleExportLimits {
    /// Maximum total frames admitted by the compiled plan.
    pub max_frames: u64,
    /// Maximum cumulative bytes charged to capture/proof accumulation.
    pub max_capture_bytes: usize,
}

impl BundleExportLimits {
    /// Production defaults: one million frames and the canonical
    /// container's 256 MiB total-size ceiling for capture/proof storage.
    pub const DEFAULT: Self = Self {
        max_frames: DEFAULT_MAX_BUNDLE_EXPORT_FRAMES,
        max_capture_bytes: Limits::DEFAULT.max_total,
    };
}

impl Default for BundleExportLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The engine identity string recorded as the bundle's `engine_version`:
/// [`EngineIdentity::certified`]'s canonical closure string plus the
/// shared animation reconstruction-law version (see the module docs).
#[must_use]
pub fn bundle_engine_version() -> String {
    format!(
        "{}:fmtl-law:{}",
        EngineIdentity::certified().closure_string(),
        fmn_anim::bundle::RECONSTRUCTION_LAW_VERSION,
    )
}

/// A decoded FMTL segment's storage/reconstruction kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BundleSegmentKind {
    /// Begin/end snapshots reconstruct every frame through the proven
    /// interpolation law.
    Pure,
    /// Every frame is stored as a canonical snapshot.
    Stateful,
    /// Captured snapshots stored as independent block bases and byte patches.
    CompactRecorded,
}

impl BundleSegmentKind {
    /// The FMTL/1 wire tag used by diagnostic front doors.
    #[must_use]
    pub const fn wire_tag(self) -> u32 {
        match self {
            Self::Pure => 0,
            Self::Stateful => 1,
            Self::CompactRecorded => 2,
        }
    }
}

/// Every refusal the FMTL/1 reader can produce.
#[derive(Debug)]
pub enum BundleReadError {
    /// Invalid normalized PCM or soundtrack framing.
    Soundtrack(&'static str),
    /// The caller has not explicitly taken responsibility for the soundtrack.
    SoundtrackRequired,
    /// Container framing, schema, version, checksum, or limit failure.
    Malformed(SerialError),
    /// A camera capture was invalid or malformed.
    Camera(fmn_render::camera::CameraSampleError),
    /// This consumer requested geometry alone from a camera-bearing frame.
    CameraTrackRequired,
    /// The bundle targets a different certified engine closure.
    EngineMismatch {
        /// Identity recorded in the bundle.
        wanted: String,
        /// Identity of this build.
        found: String,
    },
    /// Container fields disagree with the nested schedule.
    PlanInconsistent(&'static str),
    /// The schedule does not fit the public `u32` frame surface.
    FrameCountUnrepresentable {
        /// Frames scheduled by the validated plan.
        frames: i64,
    },
    /// A payload-validated table could not be reserved.
    AllocationFailed {
        /// Destination table.
        context: &'static str,
        /// Validated entry count.
        requested: usize,
    },
    /// A canonical stage snapshot refused to decode.
    Snapshot(PersistError),
    /// A requested 0-based frame is outside the schedule.
    FrameOutOfRange {
        /// Requested frame.
        index: u32,
        /// Total frames in the bundle.
        total: u32,
    },
}

impl std::fmt::Display for BundleReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Soundtrack(reason) => write!(f, "invalid FMTL soundtrack: {reason}"),
            Self::SoundtrackRequired => f.write_str("sound-bearing FMTL requires audio-aware playback; take the soundtrack explicitly before picture-only replay"),
            Self::Malformed(error) => write!(f, "malformed FMTL/1 container: {error}"),
            Self::Camera(error) => write!(f, "invalid FMTL camera capture: {error}"),
            Self::CameraTrackRequired => f.write_str(
                "camera-bearing FMTL requires camera-aware replay; geometry-only playback would discard the recorded camera",
            ),
            Self::EngineMismatch { wanted, found } => write!(
                f,
                "bundle was written for engine {wanted:?}; this reader is {found:?}"
            ),
            Self::PlanInconsistent(what) => {
                write!(f, "bundle disagrees with its nested plan: {what}")
            }
            Self::FrameCountUnrepresentable { frames } => write!(
                f,
                "timeline has {frames} frames, exceeding the reader API's u32 range"
            ),
            Self::AllocationFailed { context, requested } => {
                write!(
                    f,
                    "{context} could not reserve {requested} validated entries"
                )
            }
            Self::Snapshot(error) => write!(f, "segment snapshot refused: {error}"),
            Self::FrameOutOfRange { index, total } => {
                write!(f, "frame index {index} out of range 0..{total}")
            }
        }
    }
}

impl std::error::Error for BundleReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Malformed(error) => Some(error),
            Self::Snapshot(error) => Some(error),
            Self::Camera(error) => Some(error),
            _ => None,
        }
    }
}

/// Consecutive byte-identical recorded captures share one value. The plan
/// still supplies every output frame's clock and camera.
#[derive(Debug)]
struct RecordedRun<T> {
    first: usize,
    value: T,
}

fn recorded_run<T>(runs: &[RecordedRun<T>], frame: usize) -> Option<&RecordedRun<T>> {
    // Fully changing recordings retain direct indexing up to their first hold.
    if let Some(run) = runs.get(frame)
        && run.first == frame
    {
        return Some(run);
    }
    let end = runs.partition_point(|run| run.first <= frame);
    runs.get(end.checked_sub(1)?)
}

/// One decoded segment entry.
enum SegmentData {
    Pure {
        begin: Box<Snapshot>,
        end: Box<Snapshot>,
        path: PathFunc,
        rate: RateFunc,
    },
    Stateful {
        runs: Vec<RecordedRun<Snapshot>>,
    },
    Compact(compact::CompactFrames),
}

/// A validated FMTL/1 artifact.
///
/// Frame reconstruction is random-access and order-independent: pure
/// segments apply the exporter's proven interpolation law, while stateful
/// segments materialize one recorded snapshot. Compact recorded segments
/// retain encoded blocks and reconstruct directly from a block base.
pub struct TimelineBundle {
    plan: TimelinePlan,
    segments: Vec<SegmentData>,
    frame_count: u32,
    engine_version: String,
    cameras: Option<Vec<fmn_render::camera::CameraSample>>,
    soundtrack: Option<BundleSoundtrack>,
}

/// FMTL interpolates object-space records and their affine placement separately.
/// Two endpoint pictures can therefore both lie in XY while their intermediate
/// products leave it. Certify local XY geometry and placements that map the
/// entire XY plane back to itself throughout straight interpolation.
fn pure_requires_camera(begin: &Snapshot, end: &Snapshot, path: PathFunc) -> bool {
    if matches!(path, PathFunc::Arc { angle, axis } if angle.abs() >= fmn_anim::STRAIGHT_PATH_THRESHOLD && (axis[0] != 0.0 || axis[1] != 0.0))
    {
        return true;
    }
    let begin = begin.materialize();
    let end = end.materialize();
    let needs_camera = |entry: &fmn_mobject::Entry| {
        let placement = entry.placement();
        let [zx, zy, zz] = placement.linear()[2];
        zx != 0.0
            || zy != 0.0
            || placement.translation()[2] != 0.0
            || fmn_render::camera::planar_draw_refusal(entry).is_some()
            // With unit Z scale the preceding placed-point check already
            // examined local Z. Otherwise a flattened or underflowing scale
            // could hide nonplanar local records at this endpoint.
            || (zz != 1.0 && entry.buffer.has_nonplanar_points(fmn_mobject::Placement::IDENTITY))
    };
    // Replay visits the begin roots, even when a corresponding end entry is
    // detached. The shared DAG walk inspects each reachable handle only once.
    compact::reachable_draw_requirement(&begin, |mob, entry| {
        needs_camera(entry) || end.get(mob).is_some_and(needs_camera)
    })
    .map_or(true, |(required, _)| required)
}

impl TimelineBundle {
    /// Decode and validate an FMTL/1 artifact.
    ///
    /// The engine identity is checked before any later field is interpreted.
    /// Every snapshot is validated at load, so malformed input refuses before
    /// rendering or scrubbing. Compact recordings release decoded snapshots
    /// as they are validated instead of retaining an arena for every frame.
    ///
    /// # Errors
    /// [`BundleReadError`] for every named FMTL/1 refusal.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, BundleReadError> {
        let mut reader = Reader::open(
            bytes,
            SURROUND_TIMELINE_BUNDLE_SCHEMA,
            Limits::DEFAULT,
            UnknownPolicy::Strict,
        )
        .map_err(BundleReadError::Malformed)?;
        if matches!(reader.version().1, 2 | 4) {
            return audio::read_envelope(bytes);
        }
        let wanted = reader
            .get_str()
            .map_err(BundleReadError::Malformed)?
            .to_owned();
        let found = bundle_engine_version();
        if wanted != found {
            return Err(BundleReadError::EngineMismatch { wanted, found });
        }
        let fps = reader.get_u32().map_err(BundleReadError::Malformed)?;
        let plan =
            TimelinePlan::from_bytes(reader.get_bytes().map_err(BundleReadError::Malformed)?)
                .map_err(|error| match error {
                    fmn_anim::timeline::TimelineError::Serial(serial) => {
                        BundleReadError::Malformed(serial)
                    }
                    fmn_anim::timeline::TimelineError::Malformed(what) => {
                        BundleReadError::PlanInconsistent(what)
                    }
                })?;
        if plan.fps() != fps {
            return Err(BundleReadError::PlanInconsistent("fps"));
        }
        let plan_frame_count = plan.total_frames();
        let frame_count = u32::try_from(plan_frame_count).map_err(|_| {
            BundleReadError::FrameCountUnrepresentable {
                frames: plan_frame_count,
            }
        })?;
        let segment_count = usize::try_from(reader.get_u32().map_err(BundleReadError::Malformed)?)
            .map_err(|_| BundleReadError::PlanInconsistent("segment count exceeds host width"))?;
        if segment_count != plan.segments().len() {
            return Err(BundleReadError::PlanInconsistent("segment count"));
        }
        if segment_count > reader.remaining() {
            return Err(BundleReadError::PlanInconsistent(
                "segment table exceeds payload",
            ));
        }

        let binding = Stage::new();
        let mut compact_work = compact::MAX_SNAPSHOT_WORK;
        let mut compact_storage = DEFAULT_MAX_BUNDLE_BYTES;
        if reader.version().1 == 3 {
            let needed = segment_count.saturating_mul(std::mem::size_of::<SegmentData>());
            compact_storage =
                compact_storage
                    .checked_sub(needed)
                    .ok_or(BundleReadError::Malformed(SerialError::SizeLimit {
                        needed,
                        limit: DEFAULT_MAX_BUNDLE_BYTES,
                    }))?;
        }
        let mut segments = Vec::new();
        segments.try_reserve_exact(segment_count).map_err(|_| {
            BundleReadError::AllocationFailed {
                context: "segment table",
                requested: segment_count,
            }
        })?;
        for planned in plan.segments() {
            let kind = reader.get_u8().map_err(BundleReadError::Malformed)?;
            let segment = match kind {
                0 => {
                    let begin = reader.get_bytes().map_err(BundleReadError::Malformed)?;
                    let end = reader.get_bytes().map_err(BundleReadError::Malformed)?;
                    let path = path_from_tag(reader.get_u8().map_err(BundleReadError::Malformed)?)
                        .ok_or(BundleReadError::PlanInconsistent("path tag"))?;
                    let rate = rate_from_tag(reader.get_u8().map_err(BundleReadError::Malformed)?)
                        .ok_or(BundleReadError::PlanInconsistent("rate tag"))?;
                    let decode_snapshot = |bytes: &[u8]| -> Result<Box<Snapshot>, BundleReadError> {
                        Ok(Box::new(
                            Snapshot::from_bytes(bytes, &binding)
                                .map_err(BundleReadError::Snapshot)?
                                .snapshot,
                        ))
                    };
                    SegmentData::Pure {
                        begin: decode_snapshot(begin)?,
                        end: decode_snapshot(end)?,
                        path,
                        rate,
                    }
                }
                1 => {
                    let encoded_frame_count =
                        reader.get_u32().map_err(BundleReadError::Malformed)?;
                    if i64::from(encoded_frame_count) != planned.n_frames {
                        return Err(BundleReadError::PlanInconsistent(
                            "stateful segment frame count",
                        ));
                    }
                    let decoded_frame_count =
                        usize::try_from(encoded_frame_count).map_err(|_| {
                            BundleReadError::PlanInconsistent(
                                "stateful frame count exceeds host width",
                            )
                        })?;
                    if decoded_frame_count > reader.remaining() / std::mem::size_of::<u64>() {
                        return Err(BundleReadError::PlanInconsistent(
                            "stateful frame table exceeds payload",
                        ));
                    }
                    let mut runs = Vec::new();
                    let mut previous = None;
                    for frame in 0..decoded_frame_count {
                        let bytes = reader.get_bytes().map_err(BundleReadError::Malformed)?;
                        if previous == Some(bytes) {
                            continue;
                        }
                        let snapshot = Snapshot::from_bytes(bytes, &binding)
                            .map_err(BundleReadError::Snapshot)?
                            .snapshot;
                        runs.try_reserve(1)
                            .map_err(|_| BundleReadError::AllocationFailed {
                                context: "stateful frame runs",
                                requested: runs.len() + 1,
                            })?;
                        runs.push(RecordedRun {
                            first: frame,
                            value: snapshot,
                        });
                        previous = Some(bytes);
                    }
                    SegmentData::Stateful { runs }
                }
                2 if reader.version().1 == 3 => {
                    let expected = u32::try_from(planned.n_frames)
                        .map_err(|_| BundleReadError::PlanInconsistent("compact frame count"))?;
                    let frames = compact::CompactFrames::read_from(
                        &mut reader,
                        expected,
                        &mut compact_work,
                        &mut compact_storage,
                    )?;
                    SegmentData::Compact(frames)
                }
                _ => {
                    return Err(BundleReadError::PlanInconsistent("segment kind tag"));
                }
            };
            segments.push(segment);
        }
        let camera_budget = (reader.version().1 == 3).then_some(&mut compact_storage);
        let cameras = camera::read_track(&mut reader, frame_count, camera_budget)?;
        reader.finish().map_err(BundleReadError::Malformed)?;
        Ok(Self {
            plan,
            segments,
            frame_count,
            engine_version: found,
            cameras,
            soundtrack: None,
        })
    }

    /// Total frames in the bundle.
    #[must_use]
    pub const fn frame_count(&self) -> u32 {
        self.frame_count
    }

    /// The schedule's frame rate.
    #[must_use]
    pub fn fps(&self) -> u32 {
        self.plan.fps()
    }

    /// Duration on the exact frame grid, in seconds.
    #[must_use]
    pub fn duration_seconds(&self) -> f64 {
        self.plan.duration()
    }

    /// The certified engine closure this artifact targets.
    #[must_use]
    pub fn engine_version(&self) -> &str {
        &self.engine_version
    }

    /// Authored labels, in authored order.
    #[must_use]
    pub fn labels(&self) -> &[Label] {
        self.plan.labels()
    }

    /// Resolve an authored label to its 0-based frame.
    #[must_use]
    pub fn frame_of_label(&self, name: &str) -> Option<u32> {
        self.plan
            .frame_of_label(name)
            .and_then(|frame| frame.checked_sub(1))
            .and_then(|frame| u32::try_from(frame).ok())
    }

    /// Number of authored segments.
    #[must_use]
    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    /// The 0-based, half-open global frame range owned by one authored
    /// segment.
    ///
    /// This is the public scheduling seam used by output subdivision. The
    /// range comes from the validated nested plan rather than being
    /// reconstructed from durations, so rounding stays identical to ordinary
    /// bundle playback.
    #[must_use]
    pub fn segment_frame_range(&self, index: usize) -> Option<std::ops::Range<u32>> {
        let segment = self.plan.segments().get(index)?;
        let start = segment.base_frame;
        let end = start.checked_add(segment.n_frames)?;
        Some(u32::try_from(start).ok()?..u32::try_from(end).ok()?)
    }

    /// Exclusive end of the authored segment containing a displayable frame.
    /// Zero-frame segments own no samples and introduce no extra holds.
    #[must_use]
    pub fn segment_end_at_frame(&self, frame: u32) -> Option<u32> {
        let (ordinal, _) = self.plan.locate(i64::from(frame) + 1)?;
        Some(self.segment_frame_range(ordinal)?.end)
    }

    /// Storage/reconstruction kind of one segment.
    #[must_use]
    pub fn segment_kind(&self, index: usize) -> Option<BundleSegmentKind> {
        self.segments.get(index).map(|segment| match segment {
            SegmentData::Pure { .. } => BundleSegmentKind::Pure,
            SegmentData::Stateful { .. } => BundleSegmentKind::Stateful,
            SegmentData::Compact(_) => BundleSegmentKind::CompactRecorded,
        })
    }

    /// Whether a renderer at a fixed viewport may reuse the first frame's
    /// finished pixels for the second frame. The picture includes every
    /// recorded camera property. Playback clocks and audio remain frame-specific.
    #[must_use]
    pub fn shares_picture(&self, first: u32, second: u32) -> bool {
        if first >= self.frame_count || second >= self.frame_count {
            return false;
        }
        if first == second {
            return true;
        }
        if self
            .cameras
            .as_ref()
            .is_some_and(|samples| samples[first as usize] != samples[second as usize])
        {
            return false;
        }
        self.recorded_source_frame(first)
            .is_some_and(|source| self.recorded_source_frame(second) == Some(source))
    }

    fn recorded_source_frame(&self, index: u32) -> Option<u32> {
        let (segment, offset) = self.plan.locate(i64::from(index) + 1)?;
        let frame = usize::try_from(offset - 1).ok()?;
        let source = match self.segments.get(segment)? {
            SegmentData::Pure { .. } => return None,
            SegmentData::Stateful { runs } => recorded_run(runs, frame)?.first,
            SegmentData::Compact(frames) => {
                let (block, local) = frames.frame(frame)?;
                frame - local + block.snapshot_index(local)?
            }
        };
        // The source is always in this frame's own segment and never later.
        index.checked_sub(u32::try_from(frame - source).ok()?)
    }

    /// Whether any visible captured draw requires Lumen's perspective camera.
    ///
    /// Recorded segments inspect their captured geometry. A pure segment
    /// checks the begin drawables and their matching end entries to establish
    /// that interpolating records and placement preserves the XY plane.
    /// The scan is independent of the number of reconstructed frames.
    /// Unreferenced targets and empty segments are skipped.
    /// Call before consuming this bundle into worker-shareable frame jobs.
    #[must_use]
    pub fn requires_camera(&self) -> bool {
        if self.has_camera_track() {
            return true;
        }
        fn needs_camera(snapshot: &Snapshot) -> bool {
            // If scratch for the bounded walk is unavailable, the caller
            // cannot establish that affine projection is sufficient.
            compact::reachable_camera_requirement(&snapshot.materialize())
                .map_or(true, |(required, _)| required)
        }
        self.segments
            .iter()
            .zip(self.plan.segments())
            .any(|(data, planned)| {
                planned.n_frames != 0
                    && match data {
                        SegmentData::Pure {
                            begin, end, path, ..
                        } => pure_requires_camera(begin, end, *path),
                        SegmentData::Stateful { runs } => {
                            runs.iter().any(|run| needs_camera(&run.value))
                        }
                        SegmentData::Compact(frames) => frames.requires_camera(),
                    }
            })
    }

    /// Reconstruct a 0-based frame as an independent Stage.
    ///
    /// # Errors
    /// [`BundleReadError::FrameOutOfRange`] for an invalid frame, or
    /// [`BundleReadError::PlanInconsistent`] if decoded storage no longer
    /// agrees with the validated plan.
    pub fn stage_at(&self, index: u32) -> Result<Stage, BundleReadError> {
        if self.has_camera_track() {
            return Err(BundleReadError::CameraTrackRequired);
        }
        self.stage_at_inner(index)
    }

    fn stage_at_inner(&self, index: u32) -> Result<Stage, BundleReadError> {
        self.require_picture_only()?;
        let total = self.frame_count();
        let global = i64::from(index) + 1;
        let (segment_index, offset) = self
            .plan
            .locate(global)
            .ok_or(BundleReadError::FrameOutOfRange { index, total })?;
        let planned =
            self.plan
                .segments()
                .get(segment_index)
                .ok_or(BundleReadError::PlanInconsistent(
                    "located segment missing from plan",
                ))?;
        let fps = self.plan.fps();
        let segment = self
            .segments
            .get(segment_index)
            .ok_or(BundleReadError::PlanInconsistent(
                "located segment missing from bundle",
            ))?;
        let mut stage = match segment {
            SegmentData::Pure {
                begin,
                end,
                path,
                rate,
            } => {
                let alpha = planned.sample_alpha(offset, fps);
                interpolate_between(begin, end, bundle_sub_alpha(alpha, rate), *path)
            }
            SegmentData::Stateful { runs } => {
                let frame = usize::try_from(offset - 1).unwrap_or(usize::MAX);
                let run = recorded_run(runs, frame).ok_or(BundleReadError::PlanInconsistent(
                    "missing stateful frame run",
                ))?;
                run.value.materialize()
            }
            SegmentData::Compact(frames) => {
                frames.materialize(usize::try_from(offset - 1).unwrap_or(usize::MAX))?
            }
        };
        stage.set_time_from_clock(global as f64 / f64::from(fps));
        Ok(stage)
    }
}

/// A bundle export failure.
#[derive(Debug)]
pub enum BundleError {
    /// A segment driver (or the clock beneath it) refused the run.
    Anim(AnimError),
    /// A canonical-container write refused (size limits).
    Serial(SerialError),
    /// A just-written snapshot failed its own decode during the proof —
    /// an exporter bug, surfaced loudly rather than masked as stateful.
    Persist(PersistError),
    /// The driver's segment report disagrees with the compiled plan —
    /// the two share one clock math, so a drift here is an engine bug.
    PlanDrift(&'static str),
    /// The compiled plan exceeds the declared whole-export work budget.
    /// This refusal happens before frame one and before scene mutation.
    FrameLimitExceeded {
        /// Frames scheduled by the compiled plan.
        frames: u64,
        /// Maximum frames admitted by the active limits.
        max_frames: u64,
    },
    /// Capture/proof accumulation exceeds its cumulative byte budget.
    CaptureLimitExceeded {
        /// The table or snapshot allocation being charged.
        context: &'static str,
        /// Cumulative bytes the operation would require.
        needed: usize,
        /// Active cumulative byte ceiling.
        limit: usize,
    },
    /// A bounded, precharged destination reservation failed.
    AllocationFailed {
        /// Destination table being reserved.
        context: &'static str,
        /// Elements requested after count validation.
        requested: usize,
    },
}

impl std::fmt::Display for BundleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Anim(e) => write!(f, "timeline run failed: {e}"),
            Self::Serial(e) => write!(f, "bundle serialization refused: {e}"),
            Self::Persist(e) => write!(f, "snapshot round-trip failed during proof: {e}"),
            Self::PlanDrift(what) => write!(f, "segment report drifts from the plan: {what}"),
            Self::FrameLimitExceeded { frames, max_frames } => write!(
                f,
                "timeline bundle needs {frames} frames, exceeding the {max_frames}-frame export budget"
            ),
            Self::CaptureLimitExceeded {
                context,
                needed,
                limit,
            } => write!(
                f,
                "timeline bundle {context} needs {needed} cumulative bytes, exceeding the {limit}-byte capture budget"
            ),
            Self::AllocationFailed { context, requested } => write!(
                f,
                "timeline bundle {context} could not reserve {requested} validated entries"
            ),
        }
    }
}

impl std::error::Error for BundleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Anim(e) => Some(e),
            Self::Serial(e) => Some(e),
            Self::Persist(e) => Some(e),
            Self::PlanDrift(_)
            | Self::FrameLimitExceeded { .. }
            | Self::CaptureLimitExceeded { .. }
            | Self::AllocationFailed { .. } => None,
        }
    }
}

impl From<AnimError> for BundleError {
    fn from(e: AnimError) -> Self {
        Self::Anim(e)
    }
}

impl From<SerialError> for BundleError {
    fn from(e: SerialError) -> Self {
        Self::Serial(e)
    }
}

/// Cumulative capture/proof allocation account. It deliberately never
/// refunds a charge: released pure-proof frames reduce peak memory, while the
/// monotone account also bounds total serialization work across segments.
struct CaptureBudget {
    limit: usize,
    charged: usize,
}

impl CaptureBudget {
    fn new(limit: usize) -> Self {
        Self { limit, charged: 0 }
    }

    fn charge(&mut self, additional: usize, context: &'static str) -> Result<(), BundleError> {
        let needed =
            self.charged
                .checked_add(additional)
                .ok_or(BundleError::CaptureLimitExceeded {
                    context,
                    needed: usize::MAX,
                    limit: self.limit,
                })?;
        if needed > self.limit {
            return Err(BundleError::CaptureLimitExceeded {
                context,
                needed,
                limit: self.limit,
            });
        }
        self.charged = needed;
        Ok(())
    }

    fn reserve_exact<T>(
        &mut self,
        destination: &mut Vec<T>,
        additional: usize,
        context: &'static str,
    ) -> Result<(), BundleError> {
        let bytes = additional.checked_mul(std::mem::size_of::<T>()).ok_or(
            BundleError::CaptureLimitExceeded {
                context,
                needed: usize::MAX,
                limit: self.limit,
            },
        )?;
        self.charge(bytes, context)?;
        destination
            .try_reserve_exact(additional)
            .map_err(|_| BundleError::AllocationFailed {
                context,
                requested: additional,
            })
    }
}

/// One serialized segment entry.
enum SegmentEntry {
    /// Kind 0: reconstructible from begin/end snapshots through the
    /// player's record-lerp law — proven frame by frame at export time.
    Pure {
        begin: Vec<u8>,
        end: Vec<u8>,
        path: u8,
        rate: u8,
    },
    /// Kind 1: every frame's snapshot, verbatim.
    Stateful { frames: Vec<Vec<u8>> },
}

/// Nominate a segment for kind-0 export: the pure classification the
/// drivers already computed, plus the pipeline shape whole-segment record
/// interpolation can represent — no `time_span`, zero lag, every member's
/// own run time equal to the group's (so the player's `k/fps · 1/run_time`
/// is the engine's per-animation divisor, bit for bit), and one shared
/// catalog rate function. The path is nominated [`PathFunc::Straight`].
/// Curved method animations are pure for native reconstruction, but only
/// qualify for this serialized law when the frame-by-frame proof succeeds;
/// otherwise their actual captured frames are preserved as kind 1.
fn nominate(step: &Step, report: &SegmentReport) -> Option<(PathFunc, u8)> {
    if !report.purity.is_pure() {
        return None;
    }
    match step {
        // Wait is linear by construction; FMTL/1 assigns it tag zero.
        Step::Wait(_) | Step::WaitFrames { .. } => Some((PathFunc::Straight, 0)),
        Step::Play(animations) => {
            let mut tag: Option<u8> = None;
            for animation in animations.iter() {
                let config = &animation.state().config;
                if config.lag_ratio != 0.0 || config.time_span.is_some() {
                    return None;
                }
                if config.run_time.to_bits() != report.run_time.to_bits() {
                    return None;
                }
                let this = rate_tag(&config.rate_func)?;
                match tag {
                    None => tag = Some(this),
                    Some(uniform) if uniform == this => {}
                    Some(_) => return None,
                }
            }
            Some((PathFunc::Straight, tag?))
        }
    }
}

fn canonical_f32_slices_equal(left: &[f32], right: &[f32]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(&left, &right)| {
            canonicalize_f32(left).to_bits() == canonicalize_f32(right).to_bits()
        })
}

fn canonical_f64_equal(left: f64, right: f64) -> bool {
    canonicalize_f64(left).to_bits() == canonicalize_f64(right).to_bits()
}

/// Compare complete rooted render inputs without constructing whole-frame
/// fingerprints. Both stages have been decoded against the SAME binding arena,
/// so ordered handle equality is meaningful here: an equal-looking replacement
/// must not stand in for an original shared child. Private animation copies and
/// executable/restoration bookkeeping are deliberately outside this proof.
///
/// Purity says a frame depends only on begin state and alpha. It does not say
/// that record interpolation can express changes to textures, programs, hints,
/// boolean flags or family edges. Those inputs must match too, even though the
/// player's interpolation does not write them.
fn rooted_states_equal(left: &Stage, right: &Stage) -> bool {
    if left.roots() != right.roots() {
        return false;
    }
    for (&left_root, &right_root) in left.roots().iter().zip(right.roots()) {
        let left_family = left.family(left_root);
        let right_family = right.family(right_root);
        if left_family != right_family {
            return false;
        }
        for (left_mob, right_mob) in left_family.into_iter().zip(right_family) {
            let (Some(left_entry), Some(right_entry)) = (left.get(left_mob), right.get(right_mob))
            else {
                return false;
            };
            // Invisible ValueTrackers still carry observable scene state.
            // Omitting them lets an out-and-back parameter animation pass a
            // false pure proof and disappear from the exported timeline.
            match (left.tracker(left_mob), right.tracker(right_mob)) {
                (None, None) => {}
                (Some(a), Some(b))
                    if a.kind == b.kind
                        && a.lanes
                            .into_iter()
                            .zip(b.lanes)
                            .all(|(a, b)| canonical_f64_equal(a, b)) => {}
                _ => return false,
            }
            if left_entry.buffer.schema() != right_entry.buffer.schema()
                || left_entry.buffer.len() != right_entry.buffer.len()
            {
                return false;
            }
            let left_fields = left_entry.buffer.schema().fields();
            let right_fields = right_entry.buffer.schema().fields();
            for (left_field, right_field) in left_fields.iter().zip(right_fields) {
                match (
                    left_entry.buffer.read_column(&left_field.name),
                    right_entry.buffer.read_column(&right_field.name),
                ) {
                    (Some(left_column), Some(right_column))
                        if canonical_f32_slices_equal(&left_column, &right_column) => {}
                    _ => return false,
                }
            }
            if !left_entry
                .placement()
                .coefficients()
                .into_iter()
                .zip(right_entry.placement().coefficients())
                .all(|(left, right)| canonical_f64_equal(left, right))
            {
                return false;
            }
            let left_uniforms = left_entry.uniforms();
            let right_uniforms = right_entry.uniforms();
            if !canonical_f64_equal(
                left_uniforms.is_fixed_in_frame,
                right_uniforms.is_fixed_in_frame,
            ) || !left_uniforms
                .shading
                .into_iter()
                .zip(right_uniforms.shading)
                .all(|(left, right)| canonical_f64_equal(left, right))
                || !left_uniforms
                    .clip_planes
                    .into_iter()
                    .flatten()
                    .zip(right_uniforms.clip_planes.into_iter().flatten())
                    .all(|(left, right)| canonical_f64_equal(left, right))
                || !canonical_f64_equal(
                    left_uniforms.anti_alias_width,
                    right_uniforms.anti_alias_width,
                )
                || !canonical_f64_equal(left_uniforms.glow_factor, right_uniforms.glow_factor)
                || left_uniforms.joint_type != right_uniforms.joint_type
                || left_uniforms.flat_stroke != right_uniforms.flat_stroke
                || left_uniforms.scale_stroke_with_zoom != right_uniforms.scale_stroke_with_zoom
                || left_uniforms.stroke_behind != right_uniforms.stroke_behind
                || left_uniforms.depth_test != right_uniforms.depth_test
                || left_uniforms.use_winding_fill != right_uniforms.use_winding_fill
                || left.z_index(left_mob) != right.z_index(right_mob)
                || left_entry.submobjects() != right_entry.submobjects()
                || left_entry.render_primitive() != right_entry.render_primitive()
                || left_entry
                    .buffer
                    .surface_face_order_for(left_entry.render_primitive())
                    != right_entry
                        .buffer
                        .surface_face_order_for(right_entry.render_primitive())
                || left_entry.image_resource() != right_entry.image_resource()
                || left.shape(left_mob) != right.shape(right_mob)
                || left.primitive_hint(left_mob).is_some()
                    != right.primitive_hint(right_mob).is_some()
            {
                return false;
            }
        }
    }
    true
}

/// The export-time proof (the contract's bold rule): reconstruct every
/// frame of the segment from the round-tripped begin/end snapshots through
/// the player's exact law and require bit-identity with the engine's own
/// emitted frame. `Ok(false)` means "export this segment as kind 1".
fn prove_pure_segment(
    begin_bytes: &[u8],
    end_bytes: &[u8],
    path: PathFunc,
    rate: &RateFunc,
    frame_bytes: &[Vec<u8>],
    planned: &PlannedSegment,
    fps: u32,
) -> Result<bool, BundleError> {
    // Decode exactly as the player will: fresh binding arena, strict
    // canonical container. The proof therefore covers the serialization
    // round-trip as well as the interpolation law.
    let binding = Stage::new();
    let begin = Snapshot::from_bytes(begin_bytes, &binding)
        .map_err(BundleError::Persist)?
        .snapshot;
    let end = Snapshot::from_bytes(end_bytes, &binding)
        .map_err(BundleError::Persist)?
        .snapshot;
    for (index, bytes) in frame_bytes.iter().enumerate() {
        let frame = i64::try_from(index + 1).unwrap_or(i64::MAX);
        // Use the schedule's duration kind, just as live playback does.
        // A frame-native duration must not acquire a seconds round trip.
        let alpha = planned.sample_alpha(frame, fps);
        let reconstructed = interpolate_between(&begin, &end, bundle_sub_alpha(alpha, rate), path);
        let engine = Snapshot::from_bytes(bytes, &binding)
            .map_err(BundleError::Persist)?
            .snapshot
            .materialize();
        if !rooted_states_equal(&engine, &reconstructed) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn capture_snapshot_bytes(
    snapshot: &Snapshot,
    budget: &mut CaptureBudget,
    context: &'static str,
) -> Result<Vec<u8>, BundleError> {
    let bytes = snapshot.to_bytes()?;
    budget.charge(bytes.len(), context)?;
    Ok(bytes)
}

fn clone_snapshot_bytes(
    bytes: &[u8],
    budget: &mut CaptureBudget,
    context: &'static str,
) -> Result<Vec<u8>, BundleError> {
    budget.charge(bytes.len(), context)?;
    let mut cloned = Vec::new();
    cloned
        .try_reserve_exact(bytes.len())
        .map_err(|_| BundleError::AllocationFailed {
            context,
            requested: bytes.len(),
        })?;
    cloned.extend_from_slice(bytes);
    Ok(cloned)
}

fn classify_captured_segment(
    begin: Vec<u8>,
    mut frames: Vec<Vec<u8>>,
    path: PathFunc,
    rate_tag: u8,
    planned: &PlannedSegment,
    fps: u32,
    budget: &mut CaptureBudget,
) -> Result<SegmentEntry, BundleError> {
    let path_tag =
        fmn_anim::path_tag(path).ok_or(BundleError::PlanDrift("nominated path is untaggable"))?;
    // Nomination has established identity. Resolve it for the reconstruction
    // proof, but do not infer the tag again from a compiled function address.
    let rate = rate_from_tag(rate_tag).ok_or(BundleError::PlanDrift("nominated rate tag"))?;

    if frames.is_empty() {
        let end = clone_snapshot_bytes(&begin, budget, "frameless pure end snapshot")?;
        return if prove_pure_segment(&begin, &end, path, &rate, &frames, planned, fps)? {
            Ok(SegmentEntry::Pure {
                begin,
                end,
                path: path_tag,
                rate: rate_tag,
            })
        } else {
            Ok(SegmentEntry::Stateful { frames })
        };
    }

    let proven = {
        let end = frames.last().ok_or(BundleError::PlanDrift(
            "captured segment lost its last frame",
        ))?;
        prove_pure_segment(&begin, end, path, &rate, &frames, planned, fps)?
    };
    if proven {
        let end = frames.pop().ok_or(BundleError::PlanDrift(
            "captured segment lost its last frame",
        ))?;
        Ok(SegmentEntry::Pure {
            begin,
            end,
            path: path_tag,
            rate: rate_tag,
        })
    } else {
        Ok(SegmentEntry::Stateful { frames })
    }
}

/// Export an authored timeline as one canonical FMTL/1 document.
///
/// The timeline is consumed: its schedule is compiled and budget-checked
/// first (pure — the plan that nests into the bundle), then its steps drive
/// the public segment drivers against `stage` in authored order. Each packet
/// is serialized immediately into budgeted canonical snapshot bytes; whole
/// `FramePacket` tables are never retained. Per segment, in plan order:
///
/// - **Nominated pure segments** (see `nominate`) run the export-time
///   proof (`prove_pure_segment`); passing segments export as kind 0
///   with the begin snapshot the driver recorded and the segment's last
///   emitted frame as the end snapshot.
/// - Everything else — stateful classifications, unrepresentable
///   pipelines, proof failures — exports as kind 1 with one verbatim
///   snapshot per emitted frame.
///
/// # Errors
/// [`BundleError`] — resource-limit refusals, driver failures, container size
/// limits, a snapshot round-trip failure during the proof, or a report/plan
/// drift (all named; this function never panics on scene input).
pub fn export_timeline_bundle(
    timeline: Timeline,
    stage: &mut Stage,
    rng: &RngRoot,
) -> Result<Vec<u8>, BundleError> {
    export_timeline_bundle_with_limits(timeline, stage, rng, BundleExportLimits::DEFAULT)
}

/// Export with explicit frame-work and capture-memory limits.
///
/// The compiled plan is checked against `limits.max_frames` before the first
/// frame mutates `stage`. Capture tables and canonical snapshots are charged
/// cumulatively against `limits.max_capture_bytes` before retention, and all
/// proportional table reservations are fallible.
///
/// # Errors
/// As [`export_timeline_bundle`], plus the explicit resource variants of
/// [`BundleError`].
pub fn export_timeline_bundle_with_limits(
    timeline: Timeline,
    stage: &mut Stage,
    rng: &RngRoot,
    limits: BundleExportLimits,
) -> Result<Vec<u8>, BundleError> {
    let plan = timeline.compile()?;
    let total_frames = u64::try_from(plan.total_frames())
        .map_err(|_| BundleError::PlanDrift("compiled plan has a negative frame total"))?;
    let host_frame_limit = u64::try_from(usize::MAX).unwrap_or(u64::MAX);
    let max_frames = limits.max_frames.min(host_frame_limit);
    if total_frames > max_frames {
        return Err(BundleError::FrameLimitExceeded {
            frames: total_frames,
            max_frames,
        });
    }
    let fps = timeline.fps();
    let (mut steps, _labels) = timeline.into_steps();
    if steps.len() != plan.segments().len() {
        return Err(BundleError::PlanDrift("compiled segment count"));
    }

    let mut budget = CaptureBudget::new(limits.max_capture_bytes);
    let mut clock = RationalFrameClock::new(fps).map_err(AnimError::Clock)?;
    let mut entries: Vec<SegmentEntry> = Vec::new();
    budget.reserve_exact(&mut entries, steps.len(), "segment entry table")?;
    for (index, step) in steps.iter_mut().enumerate() {
        let planned = plan.segments().get(index).ok_or(BundleError::PlanDrift(
            "the run produced more segments than the plan",
        ))?;
        let expected_frames = usize::try_from(planned.n_frames)
            .map_err(|_| BundleError::PlanDrift("segment frame count exceeds host width"))?;
        let mut frames: Vec<Vec<u8>> = Vec::new();
        budget.reserve_exact(&mut frames, expected_frames, "captured frame table")?;
        let mut capture_error = None;
        let report = {
            let mut capture = |packet: FramePacket| {
                if capture_error.is_some() {
                    return;
                }
                if frames.len() >= expected_frames {
                    capture_error = Some(BundleError::PlanDrift(
                        "the run emitted more frames than the plan",
                    ));
                    return;
                }
                match packet.state().to_bytes() {
                    Ok(bytes) => match budget.charge(bytes.len(), "captured frame snapshot") {
                        Ok(()) => frames.push(bytes),
                        Err(error) => capture_error = Some(error),
                    },
                    Err(error) => capture_error = Some(BundleError::Serial(error)),
                }
            };
            match step {
                Step::Play(animations) => {
                    play_segment(stage, &mut clock, rng, animations, false, &mut capture)?
                }
                Step::Wait(duration) => {
                    wait_segment(stage, &mut clock, rng, *duration, None, false, &mut capture)?
                }
                Step::WaitFrames { frames, .. } => wait_segment(
                    stage,
                    &mut clock,
                    rng,
                    fmn_anim::Duration::Frames(*frames),
                    None,
                    false,
                    &mut capture,
                )?,
            }
        };
        if let Some(error) = capture_error {
            return Err(error);
        }
        if report.base_frame != planned.base_frame {
            return Err(BundleError::PlanDrift("segment base frame"));
        }
        if report.n_frames != planned.n_frames {
            return Err(BundleError::PlanDrift("segment frame count"));
        }
        if frames.len() != expected_frames {
            return Err(BundleError::PlanDrift("captured frame count"));
        }

        let entry = match nominate(step, &report) {
            Some((path, rate_tag)) => {
                let begin_bytes = report
                    .begin_state
                    .as_ref()
                    .map(|snapshot| {
                        capture_snapshot_bytes(snapshot, &mut budget, "pure begin snapshot")
                    })
                    .transpose()?;
                match begin_bytes {
                    Some(begin) => classify_captured_segment(
                        begin,
                        frames,
                        path,
                        rate_tag,
                        planned,
                        fps,
                        &mut budget,
                    )?,
                    // A pure segment with no recorded begin state (a
                    // frameless schedule entry) records nothing at all.
                    None => SegmentEntry::Stateful { frames },
                }
            }
            None => SegmentEntry::Stateful { frames },
        };
        entries.push(entry);
    }

    let mut writer = Writer::new(TIMELINE_BUNDLE_SCHEMA);
    writer.put_str(&bundle_engine_version());
    writer.put_u32(fps);
    writer.put_bytes(&plan.to_bytes()?);
    writer.put_u32(wire_count(entries.len())?);
    for entry in &entries {
        match entry {
            SegmentEntry::Pure {
                begin,
                end,
                path,
                rate,
            } => {
                writer.put_u8(0);
                writer.put_bytes(begin);
                writer.put_bytes(end);
                writer.put_u8(*path);
                writer.put_u8(*rate);
            }
            SegmentEntry::Stateful { frames } => {
                writer.put_u8(1);
                writer.put_u32(wire_count(frames.len())?);
                for frame in frames {
                    writer.put_bytes(frame);
                }
            }
        }
    }
    Ok(writer.finish()?)
}

fn wire_count(needed: usize) -> Result<u32, SerialError> {
    u32::try_from(needed).map_err(|_| SerialError::SizeLimit {
        limit: usize::try_from(u32::MAX).unwrap_or(usize::MAX),
        needed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fmn_anim::timeline::TimelinePlan;
    use fmn_anim::{Transform, prepare_animation};
    use fmn_core::rate;
    use fmn_hash::serial::{Limits, Reader, UnknownPolicy};
    use fmn_mobject::animate::AnimateArgs;
    use fmn_mobject::record::{RecordBuffer, RecordSchema};
    use fmn_mobject::{Mob, Mobject};

    /// A minimal filled vmobject: points plus the style columns, over the
    /// library's record schema. No geometry crate needed at this tier.
    fn test_mobject(points: &[[f64; 3]]) -> Mobject {
        let n = points.len();
        let mut buffer = RecordBuffer::new(RecordSchema::vmobject(), n).unwrap();
        let flat: Vec<f32> = points
            .iter()
            .flat_map(|p| p.iter().map(|v| *v as f32))
            .collect();
        buffer.write_range("point", 0, &flat);
        let white: Vec<f32> = (0..n).flat_map(|_| [1.0, 1.0, 1.0, 1.0]).collect();
        buffer.write_range("stroke_rgba", 0, &white);
        let fill: Vec<f32> = (0..n).flat_map(|_| [0.5, 0.5, 0.5, 1.0]).collect();
        buffer.write_range("fill_rgba", 0, &fill);
        let widths = vec![4.0f32; n];
        buffer.write_range("stroke_width", 0, &widths);
        Mobject::from_buffer(buffer)
    }

    const TRIANGLE: &[[f64; 3]] = &[[0.0, 1.0, 0.0], [-1.0, -1.0, 0.0], [1.0, -1.0, 0.0]];

    fn stage_with_mob() -> (Stage, Mob) {
        let mut stage = Stage::new();
        let mob = stage.add(test_mobject(TRIANGLE));
        stage.add_to_scene(mob).expect("fresh handle roots");
        (stage, mob)
    }

    #[test]
    fn pure_projection_accounts_for_interpolated_local_points_and_placement() {
        let (mut stage, mob) = stage_with_mob();
        let begin = stage.snapshot();
        // A uniform zoom changes Z scale too; ordinary flat geometry still
        // qualifies for planar rendering at every intermediate sample.
        let mut scaled = begin.materialize();
        scaled
            .set_placement(
                mob,
                fmn_mobject::Placement::new(
                    [[2.0, 0.0, 0.0], [0.0, 2.0, 0.0], [0.0, 0.0, 2.0]],
                    [0.0; 3],
                ),
            )
            .unwrap();
        assert!(!pure_requires_camera(
            &begin,
            &scaled.snapshot(),
            PathFunc::Straight
        ));

        // World Z is zero at both endpoints. At alpha one half the first
        // local point is (0.5, 1, -0.5) and the interpolated z'=0.5x+z
        // sends it to z=-0.25.
        let end_points = [1.0, 1.0, -1.0, 0.0, -1.0, 0.0, 2.0, -1.0, -2.0];
        stage
            .get_mut(mob)
            .unwrap()
            .buffer
            .write_range("point", 0, &end_points);
        stage
            .set_placement(
                mob,
                fmn_mobject::Placement::new(
                    [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [1.0, 0.0, 1.0]],
                    [0.0; 3],
                ),
            )
            .unwrap();
        assert!(fmn_render::camera::planar_draw_refusal(stage.get(mob).unwrap()).is_none());
        for detached in [false, true] {
            if detached {
                stage.remove_from_scene(mob);
            }
            let end = stage.snapshot();
            let midpoint = interpolate_between(&begin, &end, 0.5, PathFunc::Straight);
            let entry = midpoint.get(mob).unwrap();
            let point: [f32; 3] = entry.buffer.read(0, "point").unwrap().try_into().unwrap();
            assert_eq!(
                entry.placement().apply_point(point.map(f64::from))[2],
                -0.25
            );
            assert!(fmn_render::camera::planar_draw_refusal(entry).is_some());
            assert!(pure_requires_camera(&begin, &end, PathFunc::Straight));
        }
    }

    #[test]
    fn pure_proof_compares_authored_triangle_order_with_identical_records() {
        let mut stage = Stage::new();
        let buffer = RecordBuffer::new(RecordSchema::vmobject(), 6).unwrap();
        let mob = stage.add(
            Mobject::from_buffer(buffer)
                .with_render_primitive(fmn_mobject::RenderPrimitive::TriangleMesh),
        );
        stage.add_to_scene(mob).unwrap();
        let before = stage.snapshot().materialize();
        stage.set_surface_face_order(mob, &[1, 0]).unwrap();
        assert!(!rooted_states_equal(&before, &stage));
        stage.set_surface_face_order(mob, &[0, 1]).unwrap();
        assert!(rooted_states_equal(&before, &stage));
    }

    #[test]
    fn pure_proof_compares_glow_uniforms_even_when_records_are_identical() {
        let (mut stage, mob) = stage_with_mob();
        let before = stage.snapshot().materialize();
        assert!(rooted_states_equal(&before, &stage));
        stage.set_glow_factor(mob, 2.0, false);
        assert!(!rooted_states_equal(&before, &stage));
        stage.set_glow_factor(mob, 0.0, false);
        assert!(rooted_states_equal(&before, &stage));
    }

    /// Read the container's top-level fields with the format's own Reader
    /// (test-side inspection, not a second parser): engine version, fps,
    /// the nested plan, and the per-segment kind tags in authored order.
    fn inspect(bytes: &[u8]) -> (String, u32, TimelinePlan, Vec<u8>) {
        let mut reader = Reader::open(
            bytes,
            TIMELINE_BUNDLE_SCHEMA,
            Limits::DEFAULT,
            UnknownPolicy::Strict,
        )
        .expect("bundle container opens");
        let engine_version = reader.get_str().expect("engine version").to_owned();
        let fps = reader.get_u32().expect("fps");
        let plan =
            TimelinePlan::from_bytes(reader.get_bytes().expect("plan")).expect("nested plan");
        let segment_count = reader.get_u32().expect("segment count") as usize;
        let mut kinds = Vec::new();
        for _ in 0..segment_count {
            let kind = reader.get_u8().expect("kind");
            assert!(kind <= 1, "test bundle carries unknown kind {kind}");
            kinds.push(kind);
            if kind == 0 {
                reader.get_bytes().expect("begin");
                reader.get_bytes().expect("end");
                reader.get_u8().expect("path");
                reader.get_u8().expect("rate");
            } else {
                let frames = reader.get_u32().expect("frames");
                for _ in 0..frames {
                    reader.get_bytes().expect("frame snapshot");
                }
            }
        }
        reader.finish().expect("container finishes cleanly");
        (engine_version, fps, plan, kinds)
    }

    /// A dyadic Transform shift (exact in floating point) over a 1s play —
    /// the segment the export-time proof should pass as kind 0.
    fn transform_shift_timeline(stage: &mut Stage, mob: Mob) -> Timeline {
        let target = stage.copy_family(mob).expect("copy");
        stage.shift(target, [2.0, 0.0, 0.0]);
        let animation =
            prepare_animation(Transform::new(mob, target), stage).expect("transform prepares");
        let mut timeline = Timeline::new(30).expect("fps");
        timeline.play(vec![animation]).expect("play step");
        timeline
    }

    #[test]
    fn wire_count_accepts_u32_max_and_refuses_one_over() {
        let max = usize::try_from(u32::MAX).unwrap_or(usize::MAX);
        assert_eq!(wire_count(max).unwrap(), u32::try_from(max).unwrap());
        if let Some(one_over) = max.checked_add(1) {
            assert!(matches!(
                wire_count(one_over),
                Err(SerialError::SizeLimit { limit, needed })
                    if limit == max && needed == one_over
            ));
        }
    }

    #[test]
    fn export_frame_budget_refuses_before_frame_one() {
        let (mut stage, mob) = stage_with_mob();
        let updater_calls = std::rc::Rc::new(std::cell::Cell::new(0_u32));
        let observed_calls = std::rc::Rc::clone(&updater_calls);
        stage
            .add_updater(
                mob,
                move |_stage, _mob| observed_calls.set(observed_calls.get() + 1),
                false,
            )
            .expect("updater registers");
        let before = stage.snapshot().to_bytes().expect("snapshot");
        let mut timeline = Timeline::new(1).expect("fps");
        timeline.wait(2.0).expect("wait step");
        let rng = RngRoot::from_seed(0);
        let limits = BundleExportLimits {
            max_frames: 1,
            ..BundleExportLimits::DEFAULT
        };

        let error = export_timeline_bundle_with_limits(timeline, &mut stage, &rng, limits)
            .expect_err("two frames must exceed the one-frame export budget");
        assert!(matches!(
            error,
            BundleError::FrameLimitExceeded {
                frames: 2,
                max_frames: 1
            }
        ));
        assert_eq!(
            updater_calls.get(),
            0,
            "plan-level refusal must not enter the driver's initial updater pass"
        );
        assert_eq!(
            stage.snapshot().to_bytes().expect("snapshot after refusal"),
            before,
            "plan-level refusal must happen before frame-one mutation"
        );
    }

    #[test]
    fn captured_snapshot_accumulation_obeys_the_memory_budget() {
        let mut stage = Stage::new();
        let mut timeline = Timeline::new(1).expect("fps");
        timeline.wait(1.0).expect("wait step");
        let rng = RngRoot::from_seed(0);
        let table_bytes = std::mem::size_of::<SegmentEntry>()
            .checked_add(std::mem::size_of::<Vec<u8>>())
            .expect("two small table entries fit");
        let limits = BundleExportLimits {
            max_capture_bytes: table_bytes,
            ..BundleExportLimits::DEFAULT
        };

        let error = export_timeline_bundle_with_limits(timeline, &mut stage, &rng, limits)
            .expect_err("the first encoded snapshot must exceed the table-only budget");
        assert!(matches!(
            error,
            BundleError::CaptureLimitExceeded {
                context: "captured frame snapshot",
                needed,
                limit
            } if needed > limit && limit == table_bytes
        ));
    }

    #[test]
    fn a_provable_pure_play_exports_kind_zero() {
        let (mut stage, mob) = stage_with_mob();
        let timeline = transform_shift_timeline(&mut stage, mob);
        let rng = RngRoot::from_seed(0);
        let bytes = export_timeline_bundle(timeline, &mut stage, &rng).expect("export");
        let (engine, fps, plan, kinds) = inspect(&bytes);
        assert_eq!(engine, bundle_engine_version());
        assert_eq!(fps, 30);
        assert_eq!(plan.segments().len(), 1);
        assert_eq!(
            kinds,
            vec![0],
            "a straight Transform shift must prove reconstructible"
        );
    }

    #[test]
    fn a_pure_shared_root_transform_exports_kind_zero() {
        let mut stage = Stage::new();
        let shared = stage.add(test_mobject(TRIANGLE));
        let left = stage.add(Mobject::new());
        let right = stage.add(Mobject::new());
        stage.attach(left, shared).expect("left parent");
        stage.attach(right, shared).expect("right parent");
        stage
            .add_many_to_scene(&[left, right])
            .expect("shared roots");

        let target = stage.copy_family(shared).expect("target copy");
        stage.shift(target, [2.0, 0.0, 0.0]);
        let animation =
            prepare_animation(Transform::new(shared, target), &mut stage).expect("prepares");
        let mut timeline = Timeline::new(30).expect("fps");
        timeline.play(vec![animation]).expect("play step");

        let rng = RngRoot::from_seed(0);
        let bytes = export_timeline_bundle(timeline, &mut stage, &rng).expect("export");
        let (_, _, _, kinds) = inspect(&bytes);
        assert_eq!(
            kinds,
            vec![0],
            "shared scene roots must not force a representable transform into frame snapshots"
        );
    }

    #[test]
    fn two_exports_of_the_same_run_are_byte_identical() {
        let run = || {
            let (mut stage, mob) = stage_with_mob();
            let timeline = transform_shift_timeline(&mut stage, mob);
            let rng = RngRoot::from_seed(0);
            export_timeline_bundle(timeline, &mut stage, &rng).expect("export")
        };
        assert_eq!(run(), run(), "FMTL/1 bytes are deterministic");
    }

    #[test]
    fn a_pure_wait_exports_kind_zero() {
        let (mut stage, _mob) = stage_with_mob();
        let mut timeline = Timeline::new(30).expect("fps");
        timeline.wait(0.5).expect("wait step");
        let rng = RngRoot::from_seed(0);
        let bytes = export_timeline_bundle(timeline, &mut stage, &rng).expect("export");
        let (_, _, plan, kinds) = inspect(&bytes);
        assert_eq!(plan.segments().len(), 1);
        assert_eq!(kinds, vec![0], "a pure wait reconstructs trivially");
    }

    #[test]
    fn camera_selection_follows_visible_placed_points_and_paint() {
        let (mut stage, mob) = stage_with_mob();
        let hidden = stage.add(test_mobject(TRIANGLE));
        stage.shift(hidden, [0.0, 0.0, 2.0]);
        let requires_camera = |stage: &mut Stage| {
            let mut timeline = Timeline::new(4).unwrap();
            timeline.wait(0.5).unwrap();
            let bytes = export_timeline_bundle(timeline, stage, &RngRoot::from_seed(0)).unwrap();
            TimelineBundle::from_bytes(&bytes)
                .unwrap()
                .requires_camera()
        };
        assert!(!requires_camera(&mut stage));
        stage.shift(mob, [0.0, 0.0, 1.0]);
        assert!(requires_camera(&mut stage));
        stage.shift(mob, [0.0, 0.0, -1.0]);
        stage.get_mut(mob).unwrap().uniforms_mut().clip_planes[0] = [1.0, 0.0, 0.0, 0.0];
        assert!(requires_camera(&mut stage));
    }

    #[test]
    fn an_out_and_back_rate_fails_the_proof_and_exports_kind_one() {
        // there_and_back(1) == 0: the segment's last frame equals its
        // begin state, so begin→end record lerp can never reproduce the
        // mid-segment excursion. The proof must catch that — this is the
        // contract's "never guessed" fallback, exercised for real.
        let (mut stage, mob) = stage_with_mob();
        let args = AnimateArgs {
            rate_func: Some(rate::there_and_back),
            ..AnimateArgs::default()
        };
        let animation = mob
            .animate()
            .set_anim_args(args)
            .and_then(|b| b.shift([2.0, 0.0, 0.0]))
            .expect("animate chain builds");
        let animation = prepare_animation(animation, &mut stage).expect("prepares");
        let mut timeline = Timeline::new(30).expect("fps");
        timeline.play(vec![animation]).expect("play step");
        let rng = RngRoot::from_seed(0);
        let bytes = export_timeline_bundle(timeline, &mut stage, &rng).expect("export");
        let (_, _, _, kinds) = inspect(&bytes);
        assert_eq!(kinds, vec![1], "the proof must refuse this segment");
    }

    #[test]
    fn a_stateful_segment_exports_kind_one() {
        // A dt-updater demotes the segment to stateful by classification;
        // no proof is even attempted.
        let (mut stage, mob) = stage_with_mob();
        stage
            .add_dt_updater(
                mob,
                |stage, mob, dt| {
                    stage.shift(mob, [0.5 * dt, 0.0, 0.0]);
                },
                false,
            )
            .expect("updater registers");
        let timeline = transform_shift_timeline(&mut stage, mob);
        let rng = RngRoot::from_seed(0);
        let bytes = export_timeline_bundle(timeline, &mut stage, &rng).expect("export");
        let (_, _, _, kinds) = inspect(&bytes);
        assert_eq!(kinds, vec![1], "updaters are stateful by vocabulary");
    }

    #[test]
    fn labels_and_multiple_segments_keep_authored_order() {
        let (mut stage, mob) = stage_with_mob();
        let mut timeline = Timeline::new(30).expect("fps");
        timeline.label("start");
        let target = stage.copy_family(mob).expect("copy");
        stage.shift(target, [2.0, 0.0, 0.0]);
        let animation =
            prepare_animation(Transform::new(mob, target), &mut stage).expect("prepares");
        timeline.play(vec![animation]).expect("play step");
        timeline.label("held");
        timeline.wait(0.5).expect("wait step");
        let rng = RngRoot::from_seed(0);
        let bytes = export_timeline_bundle(timeline, &mut stage, &rng).expect("export");
        let (_, _, plan, kinds) = inspect(&bytes);
        assert_eq!(kinds.len(), 2);
        assert_eq!(plan.frame_of_label("start"), Some(1));
        assert_eq!(plan.frame_of_label("held"), Some(31));
        assert_eq!(plan.total_frames(), 45);
    }

    #[test]
    fn shared_reader_reconstructs_an_exported_artifact() {
        let (mut stage, _mob) = stage_with_mob();
        let expected = stage.snapshot().to_bytes().expect("snapshot");
        let mut timeline = Timeline::new(8).expect("fps");
        timeline.label("held").wait(0.25).expect("wait step");
        let bytes =
            export_timeline_bundle(timeline, &mut stage, &RngRoot::from_seed(0)).expect("export");

        let bundle = TimelineBundle::from_bytes(&bytes).expect("shared reader accepts export");
        assert_eq!(bundle.fps(), 8);
        assert_eq!(bundle.frame_count(), 2);
        assert_eq!(bundle.duration_seconds(), 0.25);
        assert_eq!(bundle.frame_of_label("held"), Some(0));
        assert_eq!(bundle.segment_frame_range(0), Some(0..2));
        assert_eq!(bundle.segment_frame_range(1), None);
        assert_eq!(bundle.segment_kind(0), Some(BundleSegmentKind::Pure));
        for index in 0..bundle.frame_count() {
            let reconstructed = bundle.stage_at(index).expect("frame reconstructs");
            assert_eq!(
                reconstructed
                    .snapshot()
                    .to_bytes()
                    .expect("reconstructed snapshot"),
                expected
            );
            assert_eq!(
                reconstructed.time(),
                f64::from(index + 1) / f64::from(bundle.fps())
            );
        }
        assert!(matches!(
            bundle.stage_at(2),
            Err(BundleReadError::FrameOutOfRange { index: 2, total: 2 })
        ));
    }

    #[test]
    fn shared_reader_checks_engine_identity_before_later_fields() {
        let mut writer = Writer::new(TIMELINE_BUNDLE_SCHEMA);
        writer.put_str("certified-cpu:scalar:not-this-build");
        let bytes = writer.finish().expect("small forged bundle");
        assert!(matches!(
            TimelineBundle::from_bytes(&bytes),
            Err(BundleReadError::EngineMismatch { .. })
        ));
    }
}
