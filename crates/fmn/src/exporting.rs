//! Export ordinary native scenes for the standalone CLI and code-free players.
//!
//! The real Scene lifecycle records its immutable captures. Playback consumes
//! FMTL/1 snapshots, not Rust callbacks. Unlike the declarative Timeline export,
//! this route does not guess a compact interpolation law for imperative code.
//! Native preparation with the same scene inputs yields the same bundle bytes.
//! Optional compressed-audio preparation also depends on its recorded decoder;
//! it is standard-mode work, without a certified external-decode promise. Neither
//! route attests arbitrary callbacks or a complete certified input closure.
//!
//! The original exports preserve FMTL/1 minor 0: geometry and the frame grid,
//! with replay policy supplied separately. [`export_camera_bundle_bytes`] and
//! its publication siblings record minor 1 with exact per-frame cameras, light
//! and background. Neither visual format serializes callbacks or audio. The explicit
//! [`soundtrack`] APIs add mixed PCM with caller-provided asset capabilities.
//! Picture-only entry points refuse sound rather than silently stripping it.
//! Static scenes receive one terminal still; an explicitly requested zero-frame
//! play or wait preserves an empty recording, which movie playback refuses.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fmn_config::Config;
use fmn_platform::fs::{FileSystem, FsError, StdFs};
use fmn_scene::recording::{RecordedSceneBundle, RecordingError, SceneBundleRecorder};
use fmn_scene::{BundleExportLimits, RuntimeConfig, SceneRunReport};

pub use fmn_scene::recording::CompactRecordingLimits;

use crate::SceneConstruct;

pub mod soundtrack;

mod camera;
pub use camera::{export_camera_bundle, export_camera_bundle_bytes, export_camera_bundle_with_fs};

/// Storage for the real frames observed during an imperative scene export.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BundleStorage {
    /// Original minor-0/1 snapshots with cumulative [`BundleExportLimits`].
    #[default]
    Recorded,
    /// Lossless minor-3 delta blocks with independent retention/work budgets.
    /// No callback or animation is inferred or executed during replay.
    Compact(CompactRecordingLimits),
}

/// Explicit semantic settings and bounded storage for one native scene export.
#[derive(Clone, Debug)]
pub struct BundleExportOptions {
    /// Scene timing, deterministic seed and the native typesetting template
    /// affect construction. Renderer/output policy is supplied on playback.
    pub config: Config,
    /// Cumulative snapshot/table budget and maximum admitted output frames
    /// for [`BundleStorage::Recorded`]. Compact storage carries its own limits;
    /// setting this field to a nondefault value with compact storage is refused.
    pub limits: BundleExportLimits,
    /// Explicit storage choice; existing exports default to recorded snapshots.
    pub storage: BundleStorage,
    /// Maximum complete canonical artifact size, enforced during encoding.
    pub max_output_bytes: usize,
}

impl BundleExportOptions {
    /// Resolve bundled defaults without reading ambient configuration files.
    ///
    /// # Errors
    /// Returns the existing configuration error if bundled defaults are invalid.
    pub fn new() -> Result<Self, fmn_config::ConfigError> {
        Ok(Self {
            config: Config::resolve(&[], None)?.config,
            limits: BundleExportLimits::default(),
            storage: BundleStorage::Recorded,
            max_output_bytes: fmn_scene::DEFAULT_MAX_BUNDLE_BYTES,
        })
    }

    /// Bundled scene defaults with lossless compact recording enabled.
    ///
    /// Captured geometry, camera samples, sound and callback execution keep
    /// their ordinary semantics. The independent compact budgets allow longer
    /// recordings without storing a complete snapshot for every frame.
    ///
    /// # Errors
    /// Returns the same bundled configuration error as [`Self::new`].
    pub fn compact() -> Result<Self, fmn_config::ConfigError> {
        let mut options = Self::new()?;
        options.storage = BundleStorage::Compact(CompactRecordingLimits::default());
        Ok(options)
    }

    fn recorder(&self, fps: u32, camera: bool) -> Result<SceneBundleRecorder, RecordingError> {
        match (self.storage, camera) {
            (BundleStorage::Recorded, false) => SceneBundleRecorder::new(fps, self.limits),
            (BundleStorage::Recorded, true) => {
                SceneBundleRecorder::new_render_only_with_camera(fps, self.limits)
            }
            (BundleStorage::Compact(limits), false) => {
                SceneBundleRecorder::new_compact(fps, limits)
            }
            (BundleStorage::Compact(limits), true) => {
                SceneBundleRecorder::new_compact_with_camera(fps, limits)
            }
        }
    }

    fn validate(&self) -> Result<(), BundleExportError> {
        if matches!(self.storage, BundleStorage::Compact(_))
            && self.limits != BundleExportLimits::default()
        {
            return Err(BundleExportError::InvalidOptions(
                "BundleExportOptions.limits applies to recorded storage; set limits in BundleStorage::Compact instead",
            ));
        }
        if self.config.camera.fps == 0 {
            return Err(BundleExportError::InvalidOptions(
                "bundle fps must be nonzero",
            ));
        }
        if self.max_output_bytes == 0
            || (self.storage == BundleStorage::Recorded
                && (self.limits.max_frames == 0 || self.limits.max_capture_bytes == 0))
        {
            return Err(BundleExportError::InvalidOptions(
                "bundle export budgets must be nonzero",
            ));
        }
        Ok(())
    }
}

/// A completed scene and its validated in-memory artifact.
#[derive(Debug)]
pub struct SceneBundleExport {
    /// Actual native lifecycle result, before any explicit terminal still.
    pub scene: SceneRunReport,
    /// Canonical, content-addressed FMTL/1 output.
    pub bundle: RecordedSceneBundle,
    /// Embedded audio and exact preparation receipts, absent when there are no cues.
    pub soundtrack: Option<soundtrack::BundleSoundtrackReport>,
}

/// Receipt for successfully published, no-clobber FMTL output.
#[derive(Clone, Debug)]
pub struct BundleExportReport {
    /// Published destination. No existing node is ever replaced.
    pub output: PathBuf,
    /// Lowercase hexadecimal SHA-256 of the exact file bytes.
    pub digest: String,
    /// File size in bytes.
    pub bytes: usize,
    /// Number of recorded output frames.
    pub frame_count: u32,
    /// Number of recorded play/wait segments and still holds.
    pub segment_count: usize,
    /// Actual scene time and play count (stills do not advance that clock).
    pub scene: SceneRunReport,
    /// Embedded audio and exact preparation receipts, absent when there are no cues.
    pub soundtrack: Option<soundtrack::BundleSoundtrackReport>,
}

/// Typed, fail-closed export failures; underlying errors are retained.
#[derive(Debug)]
pub enum BundleExportError {
    /// An invalid option was refused before scene execution.
    InvalidOptions(&'static str),
    /// The format cannot carry a requested side channel.
    Capability(&'static str),
    /// Native audio asset, decoder, mixer or preparation failure.
    Soundtrack(crate::rendering::RenderError),
    /// A native construction/lifecycle failure, in its original variant.
    Scene(crate::Error),
    /// Snapshot capture, allocation, clock or format validation failed.
    Recording(RecordingError),
    /// Encoding would exceed the effective canonical output limit.
    OutputLimit { needed: usize, limit: usize },
    /// Private staging, durable preparation or create-only publication failed.
    FileSystem(FsError),
}

impl fmt::Display for BundleExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidOptions(message) | Self::Capability(message) => f.write_str(message),
            Self::Soundtrack(error) => error.fmt(f),
            Self::Scene(error) => error.fmt(f),
            Self::Recording(error) => error.fmt(f),
            Self::OutputLimit { needed, limit } => {
                write!(
                    f,
                    "scene bundle needs {needed} bytes, exceeding the {limit}-byte output budget"
                )
            }
            Self::FileSystem(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for BundleExportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Soundtrack(error) => Some(error),
            Self::Scene(error) => Some(error),
            Self::Recording(error) => Some(error),
            Self::FileSystem(error) => Some(error),
            _ => None,
        }
    }
}

/// Run any native SceneConstruct once and export its actual captured frames.
///
/// Stateful updaters and noncatalog rate functions are supported: every observed
/// frame is recorded, without executing callbacks during replay. Static scenes
/// produce one terminal still, matching the ordinary native render API. Early
/// scene termination follows the runtime's normal successful EndScene contract.
///
/// Capture failure is sticky even when user code catches a play/wait error.
/// Limits bound capture work/storage, not execution of arbitrary user code or
/// the deterministic completion of an animation already in flight.
///
/// # Errors
/// Refuses invalid budgets, native errors, audio, oversized output, and malformed
/// captures. No filesystem operation occurs, including when scene code panics.
pub fn export_bundle_bytes<P: SceneConstruct + ?Sized>(
    program: &mut P,
    options: BundleExportOptions,
) -> Result<SceneBundleExport, BundleExportError> {
    export_bundle_bytes_inner(program, options, None)
}

fn export_bundle_bytes_inner<P: SceneConstruct + ?Sized>(
    program: &mut P,
    options: BundleExportOptions,
    audio: Option<(&soundtrack::BundleSoundtrackOptions, &dyn FileSystem)>,
) -> Result<SceneBundleExport, BundleExportError> {
    options.validate()?;
    let runtime = RuntimeConfig::from_config(&options.config);
    let mut recorder = options
        .recorder(runtime.effective_fps(), false)
        .map_err(BundleExportError::Recording)?;
    let typesetting = fmn_tex::TexSession::memory(options.config.tex.template.clone());
    let run = crate::run_scene_with_typography(
        program,
        runtime,
        options.config.determinism.seed,
        &mut recorder,
        &typesetting,
        &options.config.text,
        crate::typesetting::DEFAULT_PREFLIGHT_WORKERS,
    );
    let completed = match run {
        Ok(completed) => completed,
        Err(error) => {
            return Err(match recorder.into_error() {
                Some(error) => BundleExportError::Recording(error),
                None => BundleExportError::Scene(error),
            });
        }
    };
    if audio.is_none() && !completed.scene().sound_requests().is_empty() {
        return Err(BundleExportError::Capability(
            "picture-only export refuses audio; use exporting::soundtrack or the audio-capable render path",
        ));
    }
    if recorder.frame_count() == 0 && !completed.scene().has_frame_duration_requests() {
        // A terminal still has no lifecycle event and does not rerun updaters.
        // The typed failure is retained by the recorder and returned by finish.
        let _ = recorder.capture_terminal_still(completed.scene().stage());
    }
    let has_explicit_show_captures = recorder.has_explicit_show_captures();
    let bundle = recorder
        .finish_with_max_bytes(options.max_output_bytes)
        .map_err(|error| match error {
            RecordingError::OutputLimit { needed, limit } => {
                BundleExportError::OutputLimit { needed, limit }
            }
            error => BundleExportError::Recording(error),
        })?;
    soundtrack::validate_recording_timing(has_explicit_show_captures, completed.scene())?;
    let (bundle, soundtrack) =
        soundtrack::finish_recording(bundle, completed.scene(), &options, audio)?;
    Ok(SceneBundleExport {
        scene: *completed.report(),
        bundle,
        soundtrack,
    })
}

/// Export a native scene as a new `.fmtl` file using the host filesystem.
///
/// All scene work, recording and production-reader validation finish before a
/// private file is staged. Publication uses the filesystem's atomic create-only
/// operation, not an existence check followed by replacement. Existing output
/// survives errors, races and unwinding panics unchanged.
///
/// # Errors
/// Returns recording errors from [`export_bundle_bytes`] or typed filesystem
/// failures. The filesystem must support create-only atomic publication.
pub fn export_bundle<P: SceneConstruct + ?Sized>(
    program: &mut P,
    output: impl AsRef<Path>,
    options: BundleExportOptions,
) -> Result<BundleExportReport, BundleExportError> {
    export_bundle_with_fs(program, output, options, Arc::new(StdFs))
}

/// [`export_bundle`] using an explicit filesystem capability (including WASM
/// hosts and deterministic VirtualFs tests).
///
/// # Errors
/// Returns the same failures as [`export_bundle`].
pub fn export_bundle_with_fs<P: SceneConstruct + ?Sized>(
    program: &mut P,
    output: impl AsRef<Path>,
    options: BundleExportOptions,
    fs: Arc<dyn FileSystem>,
) -> Result<BundleExportReport, BundleExportError> {
    let output = output.as_ref();
    if output.as_os_str().is_empty() || output.file_name().is_none() {
        return Err(BundleExportError::InvalidOptions(
            "bundle output must name a file",
        ));
    }
    let export = export_bundle_bytes(program, options)?;
    publish(export, output, fs)
}

fn publish(
    export: SceneBundleExport,
    output: &Path,
    fs: Arc<dyn FileSystem>,
) -> Result<BundleExportReport, BundleExportError> {
    let report = BundleExportReport {
        output: output.to_owned(),
        digest: export.bundle.digest.to_hex(),
        bytes: export.bundle.bytes.len(),
        frame_count: export.bundle.frame_count,
        segment_count: export.bundle.segment_count,
        scene: export.scene,
        soundtrack: export.soundtrack,
    };
    let mut writer = fs
        .begin_atomic_file(output)
        .map_err(BundleExportError::FileSystem)?;
    writer
        .write(&export.bundle.bytes)
        .map_err(BundleExportError::FileSystem)?;
    writer
        .prepare()
        .map_err(BundleExportError::FileSystem)?
        .commit_new()
        .map_err(BundleExportError::FileSystem)?;
    Ok(report)
}
