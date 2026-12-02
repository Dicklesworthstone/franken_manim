//! Native output for compiled timelines, with reconstruction on render teams.

use fmn_anim::RationalFrameClock;
use fmn_platform::fs::{FileSystem, StdFs};
use fmn_runtime::{FrameStreamError, PipelineError, PipelineStats};
use fmn_scene::SceneRunReport;
use fmn_scene::timeline_bundle::{BundleSoundtrack, SharedTimelineBundle, TimelineBundle};
use std::ops::Range;
use std::sync::Arc;

use super::{RenderError, RenderFormat, RenderOptions, RenderReport, RenderSink};

/// Render a validated FMTL artifact through the native bounded CPU pipeline.
///
/// The bundle's clock and export-time reconstruction proof remain authoritative.
/// Pure segments reconstruct from their endpoints on independent render teams;
/// stateful segments use their recorded captures and never replay callbacks.
/// Output is strictly frame-index ordered. This is compiled replay, not a claim
/// that arbitrary live native scenes have become frame-parallel.
///
/// `options.config.camera.fps` must equal the artifact's frame rate. No frame
/// resampling or alpha-zero insertion is performed. [`RenderFormat::Png`]
/// publishes only the final recorded sample, retaining the bundle's full
/// scene time and play count. It cannot reconstruct unrecorded teardown edits.
/// An empty compiled artifact is rejected before creating an output sink.
/// `options.camera` selects the existing fixed-camera path for surfaces,
/// images and dot clouds. Camera-bearing bundles instead select the native
/// camera route automatically and replay their recorded camera/light/background
/// samples. An explicit camera is refused for those bundles, not substituted.
///
/// Sound-bearing bundles require video output. Full replay preserves audio
/// tails and pads short soundtracks to the picture duration. Use
/// [`RenderOptions::render_bundle_range`] for a precisely trimmed excerpt.
/// The loaded bundle and worker-local geometry are additional to
/// `max_resident_bytes`, which bounds planned pixels and native sink storage.
/// The production decoder bounds canonical input/snapshot storage. The receipt
/// is not a full input-closure certification or video determinism promise.
///
/// # Errors
/// Preserves bundle/schema/engine failures and normal native output failures.
/// Earlier private frames are aborted on reconstruction, raster or sink error.
pub fn render_bundle(bytes: &[u8], options: RenderOptions) -> Result<RenderReport, RenderError> {
    render_bundle_with_fs(bytes, options, Arc::new(StdFs))
}

/// [`render_bundle`] with an explicit filesystem capability.
///
/// # Errors
/// Returns the same typed failures as [`render_bundle`].
pub fn render_bundle_with_fs(
    bytes: &[u8],
    options: RenderOptions,
    fs: Arc<dyn FileSystem>,
) -> Result<RenderReport, RenderError> {
    let bundle = TimelineBundle::from_bytes(bytes).map_err(RenderError::Bundle)?;
    options.render_loaded_bundle_with_fs(bundle, None, fs)
}

impl RenderOptions {
    /// Render one nonempty, zero-based, half-open recorded frame interval.
    ///
    /// Frame reconstruction uses the original global indices and recorded
    /// cameras. Output sequence numbers restart at zero; no scene callbacks,
    /// preceding frames, or source audio files are evaluated. `max_frames`
    /// bounds the selected interval, not its unrendered prefix.
    ///
    /// An attached soundtrack is cut on its own absolute sample grid. The
    /// two picture boundaries are converted independently with the established
    /// rational clock, so adjacent excerpts never lose or duplicate a sample.
    /// Missing samples are silence. Even `0..frame_count` is an explicit cut:
    /// unlike full replay, it does not retain an audio tail beyond the selection.
    /// PCM rate, channels and stored sample bits are never changed by the cut.
    ///
    /// The scene report retains the absolute ending frame, counts intersected
    /// nonempty segments, and marks an end before the recording's end as early.
    /// The artifact reports only emitted frames. A PNG takes the selection's
    /// last recorded sample. Picture-only formats still refuse attached audio.
    /// Video still requires an explicit [`super::FfmpegCapability`].
    ///
    /// # Errors
    /// As [`render_bundle`], plus empty, reversed or out-of-bounds intervals.
    /// Range, FPS and audio admission precede output sink creation.
    pub fn render_bundle_range(
        self,
        bytes: &[u8],
        frames: Range<u32>,
    ) -> Result<RenderReport, RenderError> {
        self.render_bundle_range_with_fs(bytes, frames, Arc::new(StdFs))
    }

    /// [`Self::render_bundle_range`] with an explicit filesystem capability.
    ///
    /// # Errors
    /// Returns the same failures as [`Self::render_bundle_range`].
    pub fn render_bundle_range_with_fs(
        self,
        bytes: &[u8],
        frames: Range<u32>,
        fs: Arc<dyn FileSystem>,
    ) -> Result<RenderReport, RenderError> {
        let bundle = TimelineBundle::from_bytes(bytes).map_err(RenderError::Bundle)?;
        self.render_loaded_bundle_with_fs(bundle, Some(frames), fs)
    }

    /// Consume an already validated recording without decoding it a second time.
    ///
    /// `None` selects ordinary full replay, including soundtrack tails.
    /// `Some(range)` has [`Self::render_bundle_range`]'s exact-cut semantics.
    /// This is the composition seam for hosts that inspect the schedule before
    /// choosing their output: ownership of pictures and sound transfers once.
    /// No implicit filesystem or process capability is acquired.
    ///
    /// # Errors
    /// Returns the same failures as the corresponding byte-input entry point.
    pub fn render_loaded_bundle_with_fs(
        mut self,
        mut bundle: TimelineBundle,
        selection: Option<Range<u32>>,
        fs: Arc<dyn FileSystem>,
    ) -> Result<RenderReport, RenderError> {
        let full_replay = selection.is_none();
        let frames = admit_playback(
            &mut self,
            bundle.fps(),
            bundle.frame_count(),
            bundle.has_camera_track(),
            bundle.has_soundtrack(),
            selection,
        )?;
        let mix = bundle
            .take_soundtrack()
            .map(|pcm| compiled_soundtrack(pcm, bundle.fps(), &frames, full_replay))
            .transpose()?;
        let shared = bundle.into_shared().map_err(RenderError::Bundle)?;
        render_prepared(self, &shared, frames, full_replay, mix, fs)
    }

    /// Render another output from reusable, immutable compiled inputs.
    ///
    /// Take a recording's soundtrack with [`TimelineBundle::take_soundtrack`],
    /// then consume its pictures with [`TimelineBundle::into_shared`] once.
    /// Pass that same soundtrack here for every narrated output. Both inputs
    /// are borrowed and remain usable after success, admission refusal or a
    /// failed output. Separate outputs may also use them concurrently; each
    /// render owns its bounded pipeline, frame caches and publication lifetime.
    ///
    /// No whole-recording decode or snapshot freeze is repeated per output.
    /// Workers still reconstruct selected frames with the original replay law.
    /// Audio copies only the requested sample window (the full soundtrack for
    /// full replay), without remixing, resampling or decoding source media.
    /// `None` selection preserves audio tails; `Some` is an exact cut, as in
    /// [`Self::render_bundle_range`]. Supplying sound to picture-only output
    /// refuses. Explicitly supplying no sound is the caller's extraction choice,
    /// not a certification of how these separately supplied inputs were paired.
    ///
    /// A recorded camera cannot be overridden. No ambient filesystem or process
    /// capabilities are obtained, and no destination is overwritten. Input
    /// snapshot/PCM storage is additional to the planned pixel/sink budget.
    ///
    /// # Errors
    /// The same range, clock, camera, sound and output errors as loaded replay.
    pub fn render_shared_bundle_with_fs(
        mut self,
        bundle: &SharedTimelineBundle,
        soundtrack: Option<&BundleSoundtrack>,
        selection: Option<Range<u32>>,
        fs: Arc<dyn FileSystem>,
    ) -> Result<RenderReport, RenderError> {
        let full_replay = selection.is_none();
        let frames = admit_playback(
            &mut self,
            bundle.fps(),
            bundle.frame_count(),
            bundle.has_camera_track(),
            soundtrack.is_some(),
            selection,
        )?;
        let mix = soundtrack
            .map(|pcm| borrowed_soundtrack(pcm, bundle.fps(), &frames, full_replay))
            .transpose()?;
        render_prepared(self, bundle, frames, full_replay, mix, fs)
    }
}

fn admit_playback(
    options: &mut RenderOptions,
    fps: u32,
    total: u32,
    camera: bool,
    soundtrack: bool,
    selection: Option<Range<u32>>,
) -> Result<Range<u32>, RenderError> {
    if fps != options.config.camera.fps {
        return Err(RenderError::InvalidOptions(
            "compiled frame rate must match export configuration",
        ));
    }
    let frames = admitted_frames(total, selection, options.max_frames)?;
    if camera {
        if options.camera.is_some() {
            return Err(RenderError::InvalidOptions(
                "an explicit camera cannot override a recorded FMTL camera track",
            ));
        }
        options.camera = Some(options.camera_config()?);
    }
    if soundtrack && !options.format.is_video() {
        return Err(RenderError::InvalidOptions(
            "sound-bearing FMTL requires MP4/MOV output; picture-only export must explicitly extract its soundtrack",
        ));
    }
    Ok(frames)
}

fn render_prepared(
    options: RenderOptions,
    shared: &SharedTimelineBundle,
    frames: Range<u32>,
    full_replay: bool,
    mix: Option<fmn_output::MixReport>,
    fs: Arc<dyn FileSystem>,
) -> Result<RenderReport, RenderError> {
    let play_count = if full_replay {
        shared.segment_count()
    } else {
        (0..shared.segment_count())
            .filter(|&index| {
                shared.segment_frame_range(index).is_some_and(|segment| {
                    segment.start < segment.end
                        && segment.start < frames.end
                        && frames.start < segment.end
                })
            })
            .count()
    };
    let mut clock = RationalFrameClock::new(shared.fps())
        .map_err(|error| RenderError::Scene(fmn_anim::AnimError::Clock(error).into()))?;
    clock
        .advance_frames(i64::from(frames.end))
        .map_err(|error| RenderError::Scene(fmn_anim::AnimError::Clock(error).into()))?;
    let scene = SceneRunReport {
        ended_early: frames.end < shared.frame_count(),
        play_count: u64::try_from(play_count)
            .map_err(|_| RenderError::InvalidOptions("compiled segment count exceeds u64"))?,
        time: clock.now(),
    };
    let first = if options.format == RenderFormat::Png {
        frames.end - 1
    } else {
        frames.start
    };
    let mut sink = RenderSink::new(options, fs)?;
    for (sequence, index) in (first..frames.end).enumerate() {
        let job = shared.frame_job(index).map_err(RenderError::Bundle)?;
        let pipeline = sink.pipeline.as_mut().ok_or(RenderError::InvalidOptions(
            "compiled pipeline was already finalized",
        ))?;
        if let Err(error) = pipeline.capture_compiled(job, sequence as u64) {
            // A source reservation can observe cancellation before the
            // coordinator sees its failing worker. Join before choosing
            // the diagnostic, without publishing private output frames.
            if let Some(emitter) = &sink.emitter {
                emitter.cancel();
            }
            return Err(match sink.pipeline.take() {
                Some(pipeline) => admission_failure(error, pipeline.finish()),
                None => error,
            });
        }
    }
    let finished = sink.finish_with_soundtrack(None, mix)?;
    Ok(RenderReport {
        scene,
        artifact: finished.artifact,
        emission: finished.emission,
        execution_plan: sink.plan.clone(),
        frame_pipeline: finished.frame_pipeline,
        tile_cache: finished.tile_cache,
        typesetting: fmn_tex::TypesetSessionReport::default(),
    })
}

fn admitted_frames(
    total: u32,
    selection: Option<Range<u32>>,
    maximum: u64,
) -> Result<Range<u32>, RenderError> {
    if total == 0 {
        return Err(RenderError::InvalidOptions(
            "compiled artifact has no frames to render",
        ));
    }
    let frames = selection.unwrap_or(0..total);
    if frames.start >= frames.end || frames.end > total {
        return Err(RenderError::InvalidOptions(
            "compiled frame range must be nonempty and lie inside the recording",
        ));
    }
    if u64::from(frames.end - frames.start) > maximum {
        return Err(RenderError::InvalidOptions(
            "compiled selection exceeds max_frames",
        ));
    }
    Ok(frames)
}

fn sample_interval(
    pcm: &BundleSoundtrack,
    fps: u32,
    frames: &Range<u32>,
    full_replay: bool,
) -> Result<Range<u64>, RenderError> {
    let boundary = |frame| {
        let samples = fmn_output::frames_to_samples(i64::from(frame), fps, pcm.sample_rate())
            .map_err(RenderError::Sound)?;
        u64::try_from(samples)
            .map_err(|_| RenderError::InvalidOptions("negative compiled soundtrack boundary"))
    };
    let end = boundary(frames.end)?;
    if full_replay {
        return Ok(0..end.max(pcm.sample_frames()));
    }
    let start = boundary(frames.start)?;
    if end < start {
        return Err(RenderError::InvalidOptions(
            "compiled soundtrack interval is reversed",
        ));
    }
    Ok(start..end)
}

fn compiled_soundtrack(
    pcm: BundleSoundtrack,
    fps: u32,
    frames: &Range<u32>,
    full_replay: bool,
) -> Result<fmn_output::MixReport, RenderError> {
    let interval = sample_interval(&pcm, fps, frames, full_replay)?;
    let pcm = if full_replay {
        // An owned full replay transfers the existing allocation, rather than
        // copying it just to share the borrowed-output path.
        pcm.pad_to(interval.end, fmn_scene::DEFAULT_MAX_BUNDLE_BYTES)
    } else {
        pcm.sample_window(
            interval.start,
            interval.end - interval.start,
            fmn_scene::DEFAULT_MAX_BUNDLE_BYTES,
        )
    }
    .map_err(RenderError::Bundle)?;
    Ok(pcm_report(pcm))
}

fn borrowed_soundtrack(
    pcm: &BundleSoundtrack,
    fps: u32,
    frames: &Range<u32>,
    full_replay: bool,
) -> Result<fmn_output::MixReport, RenderError> {
    let interval = sample_interval(pcm, fps, frames, full_replay)?;
    let window = pcm
        .sample_window(
            interval.start,
            interval.end - interval.start,
            fmn_scene::DEFAULT_MAX_BUNDLE_BYTES,
        )
        .map_err(RenderError::Bundle)?;
    Ok(pcm_report(window))
}

fn pcm_report(pcm: BundleSoundtrack) -> fmn_output::MixReport {
    fmn_output::MixReport {
        audio: fmn_codec::WavAudio {
            channels: pcm.channels(),
            channel_mask: pcm.channel_mask(),
            sample_rate: pcm.sample_rate(),
            format: fmn_codec::SampleFormat::F32,
            samples: pcm.into_samples(),
        },
        clipped_samples: 0,
        cues_mixed: 1,
        workers_used: 0,
        kernel: fmn_output::MixKernel::Scalar,
    }
}

// A real worker failure discovered while joining carries the root cause.
// Reservation cancellation during cleanup is not an admission diagnostic.
pub(super) fn admission_failure(
    admission: RenderError,
    joined: Result<PipelineStats, RenderError>,
) -> RenderError {
    match joined {
        Err(RenderError::Pipeline(FrameStreamError::Pipeline(failure)))
            if matches!(&failure.error, PipelineError::Cancelled) =>
        {
            admission
        }
        Err(error) => error,
        Ok(_) => admission,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm() -> BundleSoundtrack {
        BundleSoundtrack::new(
            10,
            2,
            (0_u8..30)
                .flat_map(|n| [f32::from(n) / 32.0, -f32::from(n) / 32.0])
                .collect(),
        )
        .unwrap()
    }

    #[test]
    fn adjacent_excerpts_partition_the_absolute_sample_grid() {
        // 10 Hz / 3 fps: absolute boundaries round to 0, 3, 7, 10.
        // Rounding three independent durations would incorrectly yield 9.
        let a = compiled_soundtrack(pcm(), 3, &(0..1), false).unwrap();
        let b = compiled_soundtrack(pcm(), 3, &(1..2), false).unwrap();
        let c = compiled_soundtrack(pcm(), 3, &(2..3), false).unwrap();
        assert_eq!(
            (
                a.audio.samples.len(),
                b.audio.samples.len(),
                c.audio.samples.len()
            ),
            (6, 8, 6)
        );
        let joined: Vec<_> = a
            .audio
            .samples
            .into_iter()
            .chain(b.audio.samples)
            .chain(c.audio.samples)
            .collect();
        assert_eq!(joined, pcm().samples()[..20]);
        assert_eq!(b.workers_used, 0);
        assert_eq!(b.audio.sample_rate, 10);
        assert_eq!(b.audio.channels, 2);
    }

    #[test]
    fn full_replay_preserves_tails_but_explicit_full_range_cuts_them() {
        let full = compiled_soundtrack(pcm(), 3, &(0..3), true).unwrap();
        let cut = compiled_soundtrack(pcm(), 3, &(0..3), false).unwrap();
        assert_eq!(full.audio.samples, pcm().samples());
        assert_eq!(cut.audio.samples, pcm().samples()[..20]);
    }

    #[test]
    fn short_and_late_audio_windows_pad_only_the_requested_interval() {
        let pcm = BundleSoundtrack::new(10, 1, vec![0.25; 4]).unwrap();
        let mixed = compiled_soundtrack(pcm, 3, &(1..2), false).unwrap();
        assert_eq!(mixed.audio.samples, [0.25, 0.0, 0.0, 0.0]);
        let pcm = BundleSoundtrack::new(10, 1, vec![0.25]).unwrap();
        let mixed = compiled_soundtrack(pcm, 3, &(1000..1001), false).unwrap();
        assert_eq!(mixed.audio.samples, [0.0; 4]);
    }

    #[test]
    fn frame_admission_has_no_prefix_charge_or_empty_range_escape() {
        assert_eq!(
            admitted_frames(1000, Some(997..1000), 3).unwrap(),
            997..1000
        );
        assert!(admitted_frames(1000, None, 3).is_err());
        assert!(admitted_frames(1000, Some(997..1000), 2).is_err());
        assert!(admitted_frames(0, None, 1).is_err());
        for (start, end) in [(0, 0), (2, 1), (1, 1001), (1000, 1001)] {
            assert!(admitted_frames(1000, Some(start..end), 1001).is_err());
        }
    }

    #[test]
    fn borrowed_audio_is_reusable_and_matches_owned_replay_bit_for_bit() {
        let source = pcm();
        let original: Vec<_> = source.samples().iter().map(|v| v.to_bits()).collect();
        for (range, full) in [
            (1..2, false),
            (0..3, true),
            (0..3, false),
            (1000..1001, false),
        ] {
            let borrowed = borrowed_soundtrack(&source, 3, &range, full).unwrap();
            let owned = compiled_soundtrack(pcm(), 3, &range, full).unwrap();
            assert_eq!(
                borrowed
                    .audio
                    .samples
                    .iter()
                    .map(|v| v.to_bits())
                    .collect::<Vec<_>>(),
                owned
                    .audio
                    .samples
                    .iter()
                    .map(|v| v.to_bits())
                    .collect::<Vec<_>>()
            );
            assert_eq!(borrowed.workers_used, 0);
            assert_eq!(borrowed.audio.sample_rate, source.sample_rate());
            assert_eq!(borrowed.audio.channels, source.channels());
            assert_eq!(
                source
                    .samples()
                    .iter()
                    .map(|v| v.to_bits())
                    .collect::<Vec<_>>(),
                original
            );
        }
    }

    #[test]
    fn surround_replay_preserves_speaker_positions_through_windows_and_padding() {
        for (channels, mask) in [(3, 0xb), (6, 0x3f), (6, 0x60f), (8, 0x63f)] {
            let samples: Vec<_> = (0..14)
                .flat_map(|frame| {
                    (0..channels).map(move |channel| if frame == channel { 0.25 } else { 0.0 })
                })
                .collect();
            let source =
                BundleSoundtrack::new_with_layout(10, channels, Some(mask), samples.clone())
                    .unwrap();
            for (range, full, start, frames) in [
                (0..3, true, 0, 14),
                (0..3, false, 0, 10),
                (1..2, false, 3, 4),
                (6..7, false, 20, 3),
            ] {
                let mut expected = vec![0.0; frames * usize::from(channels)];
                for (offset, sample) in expected.iter_mut().enumerate() {
                    *sample = samples
                        .get(start * usize::from(channels) + offset)
                        .copied()
                        .unwrap_or(0.0);
                }
                for mixed in [
                    borrowed_soundtrack(&source, 3, &range, full).unwrap(),
                    compiled_soundtrack(source.clone(), 3, &range, full).unwrap(),
                ] {
                    assert_eq!(mixed.audio.channels, channels);
                    assert_eq!(mixed.audio.channel_mask, Some(mask));
                    assert_eq!(mixed.audio.sample_rate, 10);
                    assert_eq!(mixed.audio.samples, expected);
                }
            }
            assert_eq!(source.samples(), samples);
        }
    }
}
