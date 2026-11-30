//! Native sound-cue composition, standalone WAV export, and input receipts.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;

use fmn_anim::FramePacket;
use fmn_codec::SampleFormat;
use fmn_config::Config;
use fmn_output::{
    AudioDecodeLimits, AudioDecodeReport, DitherPolicy, FfmpegLimitsReport, InvocationReport,
    JobLimits, MixReport, MixerConfig, ScopedAudioDecoder, SoundCue, SoundMixer,
    WavPublicationConfig, WavPublicationReport, frames_to_samples, publish_wav_new,
    seconds_to_samples,
};
use fmn_platform::clock::StdClock;
use fmn_platform::fs::{FileSystem, StdFs};
use fmn_scene::{
    CaptureReason, IntegrationError, LifecycleEvent, RuntimeConfig, SceneRunReport, SceneSink,
    SoundRequest, SoundSource, SoundTime,
};
use fmn_tex::{TexSession, TypesetSessionReport};

use super::{FfmpegCapability, RenderError, SoundtrackDecoderOptions};
use crate::SceneConstruct;

#[cfg(test)]
use fmn_output::AudioDecoder;

pub(super) const MAX_SOUND_ASSET_BYTES: usize = 64 * 1024 * 1024;
const MAX_OMITTED_INTERVALS: usize = 1_000_000;

/// Map the observed scene frame grid to a video's output frame grid.
///
/// Skipped intervals advance scene time without entering the movie. Observe
/// lifecycle boundaries in order, with the skip status that applies after
/// each boundary. All observations and mapped cues use the same scene grid.
/// Cue-relative offsets remain separate and are applied once by the mixer.
#[derive(Clone, Debug, Default)]
pub struct SoundtrackTimeline {
    last_frame: i64,
    skipping: bool,
    omitted: Vec<(i64, i64)>,
}

impl SoundtrackTimeline {
    /// Observe a nonnegative scene frame and its following skip status.
    ///
    /// # Errors
    /// A clock rewind or an exhausted interval/allocation budget. Rejected
    /// observations do not change the timeline.
    pub fn observe(&mut self, frame: i64, skipping: bool) -> Result<(), RenderError> {
        if frame < self.last_frame {
            return Err(RenderError::InvalidOptions(
                "soundtrack timeline cannot rewind an active output generation",
            ));
        }
        if self.skipping && frame > self.last_frame {
            if let Some(last) = self.omitted.last_mut()
                && last.1 == self.last_frame
            {
                last.1 = frame;
            } else {
                if self.omitted.len() >= MAX_OMITTED_INTERVALS {
                    return Err(RenderError::InvalidOptions(
                        "soundtrack skipped-interval budget exhausted",
                    ));
                }
                self.omitted.try_reserve(1).map_err(|_| {
                    RenderError::InvalidOptions("soundtrack interval allocation failed")
                })?;
                self.omitted.push((self.last_frame, frame));
            }
        }
        self.last_frame = frame;
        self.skipping = skipping;
        Ok(())
    }

    /// Rebase one observed scene-frame position after removing skipped time.
    ///
    /// # Errors
    /// A negative position or one beyond the latest observation.
    pub fn output_frame(&self, frame: i64) -> Result<i64, RenderError> {
        if frame < 0 || frame > self.last_frame {
            return Err(RenderError::InvalidOptions(
                "soundtrack timestamp is outside the observed scene timeline",
            ));
        }
        // Ordered, disjoint intervals lie within [0, last_frame], so their
        // intersection with [0, frame] cannot exceed frame or overflow i64.
        let removed: i64 = self
            .omitted
            .iter()
            .map(|&(start, end)| (frame.min(end) - start).max(0))
            .sum();
        Ok(frame - removed)
    }

    /// Rebase an absolute sample-grid position through observed skipped frame
    /// intervals. Endpoints are rounded independently on the receiving grid;
    /// a position inside an omitted interval maps to that interval's start.
    /// Negative prefixes and future cue tails remain representable.
    ///
    /// # Errors
    /// A frame/sample conversion or signed placement overflow.
    pub fn output_sample(
        &self,
        sample: i64,
        fps: u32,
        sample_rate: u32,
    ) -> Result<i64, RenderError> {
        let mut removed = 0_i128;
        for &(start, end) in &self.omitted {
            let start = frames_to_samples(start, fps, sample_rate).map_err(RenderError::Sound)?;
            let end = frames_to_samples(end, fps, sample_rate).map_err(RenderError::Sound)?;
            removed += (i128::from(sample.min(end)) - i128::from(start)).max(0);
        }
        i64::try_from(i128::from(sample) - removed)
            .map_err(|_| RenderError::Sound(fmn_output::SoundError::PlacementOutOfRange))
    }
}

/// Exact source bytes and native decode identity of one insertion-ordered cue.
///
/// Shared bytes and reports let repeated cues and subdivision receipts name
/// the same prepared input without copying its buffer or captured decoder log.
/// Provenance may use `report.source_digest` directly; it must not reopen the
/// authored path after decoding.
#[derive(Clone, Debug)]
pub struct SoundtrackInput {
    /// Actual file or immutable memory identity; memory sources are never paths.
    pub source: SoundSource,
    pub bytes: Arc<[u8]>,
    pub report: Arc<AudioDecodeReport>,
}

/// Cumulative admission limits for retained audio preparation, independent of
/// the final mixed duration. Repeated cues share source reads/decodes but each
/// retains its own mapped/resampled f64 samples.
#[derive(Clone, Copy, Debug)]
pub struct SoundtrackPreparationLimits {
    /// Insertion-ordered requests, checked before reading any source.
    pub max_cues: usize,
    /// Total bytes retained for distinct source identities, not repeated cues.
    pub max_source_bytes: usize,
    /// Total cached interleaved f32 samples; each decoder has its own limit too.
    pub max_decoded_samples: usize,
    /// Total mapped/resampled interleaved f64 samples, charged for every cue.
    pub max_prepared_samples: usize,
}

impl SoundtrackPreparationLimits {
    /// Preserve the original preparation API's per-source and mixer limits.
    pub const UNBOUNDED: Self = Self {
        max_cues: usize::MAX,
        max_source_bytes: usize::MAX,
        max_decoded_samples: usize::MAX,
        max_prepared_samples: usize::MAX,
    };
}

impl Default for SoundtrackPreparationLimits {
    fn default() -> Self {
        Self {
            max_cues: 4096,
            max_source_bytes: 256 * 1024 * 1024,
            max_decoded_samples: 16 * 1024 * 1024,
            max_prepared_samples: 32 * 1024 * 1024,
        }
    }
}

fn request_placement(
    request: &SoundRequest,
    sample_rate: u32,
    timeline: Option<&SoundtrackTimeline>,
) -> Result<(i64, u32, f64), RenderError> {
    match request.absolute_time {
        Some(time) => {
            let sample = match time {
                SoundTime::Seconds(seconds) => seconds_to_samples(seconds, sample_rate),
                SoundTime::Rational(position) => {
                    frames_to_samples(position.frames(), position.fps(), sample_rate)
                }
            }
            .map_err(RenderError::Sound)?;
            let sample = match timeline {
                Some(timeline) => {
                    timeline.output_sample(sample, request.time.fps(), sample_rate)?
                }
                None => sample,
            };
            Ok((sample, sample_rate, 0.0))
        }
        None => Ok((
            match timeline {
                Some(timeline) => timeline.output_frame(request.time.frames())?,
                None => request.time.frames(),
            },
            request.time.fps(),
            request.time_offset,
        )),
    }
}

fn charge(
    current: &mut usize,
    additional: usize,
    limit: usize,
    message: &'static str,
) -> Result<(), RenderError> {
    let next = current
        .checked_add(additional)
        .filter(|&n| n <= limit)
        .ok_or(RenderError::InvalidOptions(message))?;
    *current = next;
    Ok(())
}

/// One prepared, insertion-ordered native mix shared by complete renders and
/// absolute sample windows. Decoding, channel mapping and resampling happen
/// once; each window preserves source phase and background ducking.
#[derive(Debug)]
pub struct PreparedSceneSoundtrack {
    mixer: SoundMixer,
    inputs: Vec<SoundtrackInput>,
    invocations: Vec<InvocationReport>,
}

impl PreparedSceneSoundtrack {
    /// Observe the authored soundtrack's end without materializing its mixed
    /// PCM. Frozen memory assets use admitted metadata directly; distinct file
    /// paths are read and decoded once, within the ordinary per-asset limits,
    /// then only their frame count and sample rate are retained.
    ///
    /// This is the unrebased scene timeline, suitable for writer append
    /// operations. Reel supplies the same placement, resampling length,
    /// negative-prefix clipping and output budget policy as a real mix.
    ///
    /// # Errors
    /// Too many cues, bounded source/decode failures, or invalid placement and
    /// output budgets. No channel-mapped or resampled PCM is allocated.
    pub fn end_frame(
        fs: &dyn FileSystem,
        requests: &[SoundRequest],
        decoder: &mut ScopedAudioDecoder<'_>,
        config: MixerConfig,
        max_cues: usize,
    ) -> Result<u64, RenderError> {
        if requests.len() > max_cues {
            return Err(RenderError::InvalidOptions(
                "soundtrack cue-count budget exceeded",
            ));
        }
        let mixer = SoundMixer::new(config).map_err(RenderError::Sound)?;
        let mut sources = BTreeMap::new();
        let mut end = 0;
        for request in requests {
            let (frames, rate) = *match sources.entry(request.source.key()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let metadata = match &request.source {
                        SoundSource::Memory(data) => (data.sample_frames(), data.sample_rate()),
                        SoundSource::File(path) => {
                            let bytes = fs
                                .read_bounded(
                                    path,
                                    MAX_SOUND_ASSET_BYTES.min(
                                        usize::try_from(decoder.max_input_bytes())
                                            .unwrap_or(usize::MAX),
                                    ),
                                )
                                .map_err(|error| RenderError::SoundAsset {
                                    path: path.clone(),
                                    error,
                                })?;
                            let decoded = decoder.decode(&bytes).map_err(|error| {
                                RenderError::SoundDecode {
                                    source: Some(Box::new(request.source.key())),
                                    error,
                                }
                            })?;
                            (
                                decoded.audio.samples.len() / usize::from(decoded.audio.channels),
                                decoded.audio.sample_rate,
                            )
                        }
                    };
                    entry.insert(metadata)
                }
            };
            let (frame, fps, time_offset) = request_placement(request, config.sample_rate, None)?;
            end = end.max(
                mixer
                    .cue_end_frame(frames, rate, frame, fps, time_offset)
                    .map_err(RenderError::Sound)?,
            );
        }
        Ok(end)
    }

    /// Read and decode the exact sound requests through caller capabilities.
    ///
    /// Each distinct authored path is read once, bounded to 64 MiB, and
    /// decoded once. Memory sources share their frozen bytes and never read
    /// the filesystem; equivalent canonical PCM shares one decode. Repeated
    /// cues share that immutable source snapshot even if the filesystem changes
    /// during preparation. The injected decoder owns
    /// native PCM decoding and any governed ffmpeg fallback. `Some(timeline)` rebases
    /// cue call sites after skipped time; `None` retains absolute scene time
    /// for phase-preserving subdivision windows. Relative offsets and gains
    /// retain the native mixer's semantics in either mode.
    ///
    /// # Errors
    /// Invalid mix/placement budgets, timestamps outside the observed grid,
    /// bounded asset reads, decode failures, or invalid PCM/gain parameters.
    pub fn new(
        fs: &dyn FileSystem,
        requests: &[SoundRequest],
        decoder: &mut ScopedAudioDecoder<'_>,
        config: MixerConfig,
        timeline: Option<&SoundtrackTimeline>,
    ) -> Result<Self, RenderError> {
        Self::new_with_limits(
            fs,
            requests,
            decoder,
            config,
            timeline,
            SoundtrackPreparationLimits::UNBOUNDED,
        )
    }

    /// Prepare through the same native mixer with cumulative source, decoded
    /// and resampled storage bounds. Cue-count refusal precedes filesystem work;
    /// raw reads use the remaining budget, and mapped storage is charged before
    /// each cue is cloned/resampled. The decoder separately caps each decode.
    ///
    /// # Errors
    /// The original typed asset/decode/mix failures or a named cumulative limit.
    pub fn new_with_limits(
        fs: &dyn FileSystem,
        requests: &[SoundRequest],
        decoder: &mut ScopedAudioDecoder<'_>,
        config: MixerConfig,
        timeline: Option<&SoundtrackTimeline>,
        limits: SoundtrackPreparationLimits,
    ) -> Result<Self, RenderError> {
        if requests.len() > limits.max_cues {
            return Err(RenderError::InvalidOptions(
                "soundtrack cue-count budget exceeded",
            ));
        }
        let mut source_bytes = 0;
        let mut decoded_samples = 0;
        let mut prepared_samples = 0;
        let mut mixer = SoundMixer::new(config).map_err(RenderError::Sound)?;
        let mut inputs = Vec::new();
        inputs
            .try_reserve_exact(requests.len())
            .map_err(|_| RenderError::InvalidOptions("soundtrack input allocation failed"))?;
        let mut sources = BTreeMap::new();
        let mut invocations = Vec::new();
        for request in requests {
            let (frame, fps, time_offset) =
                request_placement(request, config.sample_rate, timeline)?;
            let (bytes, audio, report) = match sources.entry(request.source.key()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let raw_budget = MAX_SOUND_ASSET_BYTES
                        .min(limits.max_source_bytes - source_bytes)
                        .min(usize::try_from(decoder.max_input_bytes()).unwrap_or(usize::MAX));
                    let bytes: Arc<[u8]> = match &request.source {
                        SoundSource::File(path) => fs
                            .read_bounded(path, raw_budget)
                            .map(Arc::from)
                            .map_err(|error| RenderError::SoundAsset {
                                path: path.clone(),
                                error,
                            })?,
                        SoundSource::Memory(data) => {
                            if data.bytes().len() > raw_budget {
                                return Err(RenderError::InvalidOptions(
                                    "soundtrack source-byte budget exceeded",
                                ));
                            }
                            Arc::clone(data.bytes())
                        }
                    };
                    charge(
                        &mut source_bytes,
                        bytes.len(),
                        limits.max_source_bytes,
                        "soundtrack source-byte budget exceeded",
                    )?;
                    let decoded = decoder
                        .decode_with_limits(
                            &bytes,
                            &AudioDecodeLimits {
                                max_input_bytes: raw_budget as u64,
                                max_samples: (limits.max_decoded_samples - decoded_samples) as u64,
                            },
                        )
                        .map_err(|error| RenderError::SoundDecode {
                            source: Some(Box::new(request.source.key())),
                            error,
                        })?;
                    charge(
                        &mut decoded_samples,
                        decoded.audio.samples.len(),
                        limits.max_decoded_samples,
                        "soundtrack decoded-sample budget exceeded",
                    )?;
                    let report = Arc::new(decoded.report);
                    if let Some(invocation) = &report.invocation {
                        invocations.try_reserve(1).map_err(|_| {
                            RenderError::InvalidOptions("soundtrack invocation allocation failed")
                        })?;
                        invocations.push(invocation.clone());
                    }
                    entry.insert((bytes, decoded.audio, report))
                }
            };
            // Budget sizing only: the native mixer's resampler owns the actual
            // channel mapping and samples. Its output uses ceil(n * out / in).
            let input_frames = audio.samples.len() / usize::from(audio.channels);
            let output_frames = ((input_frames as u128) * u128::from(config.sample_rate))
                .div_ceil(u128::from(audio.sample_rate));
            let count = output_frames
                .checked_mul(u128::from(config.channels))
                .and_then(|n| usize::try_from(n).ok())
                .ok_or(RenderError::InvalidOptions(
                    "soundtrack prepared-sample count overflow",
                ))?;
            charge(
                &mut prepared_samples,
                count,
                limits.max_prepared_samples,
                "soundtrack prepared-sample budget exceeded",
            )?;
            mixer
                .add(SoundCue {
                    audio: audio.clone(),
                    frame,
                    fps,
                    time_offset,
                    gain: request.gain,
                    gain_to_background: request.gain_to_background,
                })
                .map_err(RenderError::Sound)?;
            inputs.push(SoundtrackInput {
                source: request.source.clone(),
                bytes: Arc::clone(bytes),
                report: Arc::clone(report),
            });
        }
        Ok(Self {
            mixer,
            inputs,
            invocations,
        })
    }

    /// Set the complete mix's minimum duration, counted in output sample
    /// frames. Explicit windows retain their own exact length.
    #[must_use]
    pub fn with_timeline_frames(mut self, sample_frames: u64) -> Self {
        self.mixer = self.mixer.with_timeline_frames(sample_frames);
        self
    }

    /// Mix the complete prepared timeline, including cue tails.
    ///
    /// # Errors
    /// The native mixer's worker, output-budget and sample-accumulation errors.
    pub fn mix(&self, threads: usize) -> Result<MixReport, RenderError> {
        self.mixer.mix(threads).map_err(RenderError::Sound)
    }

    /// Mix exactly one half-open interval of the absolute output-sample grid.
    /// No prefix or future tail is allocated. Convert the start and end scene
    /// positions independently with `frames_to_samples` to avoid rounding
    /// gaps between adjacent clips on non-dividing frame rates.
    ///
    /// # Errors
    /// The native mixer's range, worker, output-budget and accumulation errors.
    pub fn mix_window(
        &self,
        start_sample_frame: u64,
        sample_frames: u64,
        threads: usize,
    ) -> Result<MixReport, RenderError> {
        self.mixer
            .mix_window(start_sample_frame, sample_frames, threads)
            .map_err(RenderError::Sound)
    }

    /// Inputs in authored cue order, retaining the bytes actually decoded.
    #[must_use]
    pub fn inputs(&self) -> &[SoundtrackInput] {
        &self.inputs
    }

    /// Actual media-decode invocations in first-source-use order; repeated
    /// uses of one cached source do not repeat its invocation. These may overlap an
    /// already-running video encoder and must be reported separately from
    /// that boundary's encode/mux execution order. Native PCM WAV adds none.
    #[must_use]
    pub fn invocations(&self) -> Vec<InvocationReport> {
        self.invocations.clone()
    }
}

/// Native WAV export of an ordinary scene's sound requests.
///
/// The scene still executes its normal animations and updaters. No pixel
/// buffers, render teams, or video encoder are created. PCM WAV decodes
/// natively. Recognized compressed sources can use an explicit governed
/// ffmpeg capability in standard mode; certified mode requires native PCM.
/// Output is canonical signed 16-bit PCM, at the explicit mixer's sample rate
/// and mono/stereo layout. Dither is disabled by default; callers can request
/// seeded, sample-counter TPDF when reducing the mixed floating-point audio.
/// AAC/video quality settings
/// are irrelevant to this native artifact and are not consulted.
#[derive(Debug, Clone)]
pub struct SoundtrackRenderOptions {
    /// New file destination. An existing file is never replaced.
    pub output: PathBuf,
    /// Existing scene clock, seed and native typesetting configuration.
    /// Camera resolution, raster quality and render engine are not used.
    pub config: Config,
    /// Output sample rate, speaker layout and per-cue/timeline frame bound.
    /// The output-byte ceiling below can impose a smaller sample-frame bound.
    pub mixer: MixerConfig,
    /// Explicit PCM reduction policy. TPDF is keyed by the interleaved output
    /// sample index, so a seed produces identical bytes at every worker count.
    pub dither: DitherPolicy,
    /// Per-source input and decoded-sample bounds, including compressed expansion.
    pub decode: AudioDecodeLimits,
    /// Cumulative source, decoded and per-cue prepared-storage admission.
    pub preparation: SoundtrackPreparationLimits,
    /// Explicit optional authority to decode recognized compressed sources.
    /// Native WAV never locates or starts ffmpeg. No ambient fallback is added.
    pub ffmpeg: Option<FfmpegCapability>,
    /// Bounds for each governed external decode, validated before scene code.
    pub ffmpeg_limits: JobLimits,
    /// Nonzero ceiling for mixer workers. Reported workers are those used.
    pub threads: NonZeroUsize,
    /// Maximum absolute scene time in frame-clock ticks, and maximum number
    /// of capture requests. Skipped time also counts against the clock limit.
    pub max_scene_frames: u64,
    /// Complete WAV artifact ceiling, including its 44-byte legacy or
    /// 68-byte extensible RIFF header.
    /// Mixer allocation is bounded to the representable S16 payload first.
    /// Source decoding retains its existing 64 MiB per-file input bound.
    pub max_output_bytes: u64,
    /// Attach the configured persistent typeset cache if construction uses it.
    pub typeset_cache: bool,
    /// Ceiling for the scene's declared native typesetting preflight.
    pub typeset_preflight_workers: NonZeroUsize,
}

impl SoundtrackRenderOptions {
    /// Bundled scene defaults, 48 kHz stereo, and one native mixer worker.
    ///
    /// # Errors
    /// Returns the existing configuration error if bundled defaults fail.
    pub fn new(output: impl Into<PathBuf>) -> Result<Self, fmn_config::ConfigError> {
        Ok(Self {
            output: output.into(),
            config: Config::resolve(&[], None)?.config,
            mixer: MixerConfig::default(),
            dither: DitherPolicy::None,
            decode: AudioDecodeLimits::default(),
            preparation: SoundtrackPreparationLimits::default(),
            ffmpeg: None,
            ffmpeg_limits: JobLimits::default(),
            threads: NonZeroUsize::MIN,
            max_scene_frames: 1_000_000,
            max_output_bytes: 64 * 1024 * 1024,
            typeset_cache: true,
            typeset_preflight_workers: crate::typesetting::DEFAULT_PREFLIGHT_WORKERS,
        })
    }

    fn admitted_mixer(&self) -> Result<MixerConfig, RenderError> {
        if self.output.as_os_str().is_empty() || self.output.file_name().is_none() {
            return Err(RenderError::InvalidOptions(
                "soundtrack output must name a file",
            ));
        }
        if self.max_scene_frames == 0 {
            return Err(RenderError::InvalidOptions(
                "soundtrack scene-frame limit must be nonzero",
            ));
        }
        if self.preparation.max_cues == 0
            || self.preparation.max_source_bytes == 0
            || self.preparation.max_decoded_samples == 0
            || self.preparation.max_prepared_samples == 0
        {
            return Err(RenderError::InvalidOptions(
                "soundtrack preparation budgets must be nonzero",
            ));
        }
        // Validate the authored channel/rate/timeline policy before using any
        // fields in byte-budget arithmetic, and before executing scene code.
        SoundMixer::new(self.mixer)
            .and_then(|mixer| mixer.mix(self.threads.get()))
            .map_err(RenderError::Sound)?;
        if self
            .mixer
            .sample_rate
            .checked_mul(u32::from(self.mixer.channels) * 2)
            .is_none()
        {
            return Err(RenderError::InvalidOptions(
                "soundtrack sample rate exceeds WAV byte-rate representation",
            ));
        }
        let header_bytes = if self.mixer.channel_mask.is_some() {
            68
        } else {
            44
        };
        let payload =
            self.max_output_bytes
                .checked_sub(header_bytes)
                .ok_or(RenderError::InvalidOptions(
                    "soundtrack byte budget is smaller than a WAV header",
                ))?;
        // RIFF's 32-bit size excludes its first eight bytes. Explicit speaker
        // layouts need the larger extensible header, even for mono/stereo.
        let payload = payload.min(u64::from(u32::MAX) - (header_bytes - 8));
        let frames = payload / (u64::from(self.mixer.channels) * 2);
        if frames == 0 {
            return Err(RenderError::InvalidOptions(
                "soundtrack byte budget must hold at least one PCM sample frame",
            ));
        }
        Ok(MixerConfig {
            max_output_frames: self.mixer.max_output_frames.min(frames),
            ..self.mixer
        })
    }

    fn decoder_options(&self) -> SoundtrackDecoderOptions {
        SoundtrackDecoderOptions {
            decode: self.decode.clone(),
            preparation: self.preparation,
            ffmpeg_limits: self.ffmpeg_limits.clone(),
        }
    }
}

/// Completed native WAV and the scene that authored it.
///
/// Audio reports sample frames and actual mixer workers; it has no fictitious
/// pixel pipeline or video-frame count. This is an artifact receipt, not a
/// complete certified input-closure manifest for caller-authored scene code.
#[derive(Debug, Clone)]
pub struct SoundtrackRenderReport {
    /// Exact rational scene time and play count.
    pub scene: SceneRunReport,
    /// Published WAV path, digest, sample frames, cue count and clipping count.
    pub artifact: WavPublicationReport,
    /// Native output sample rate.
    pub sample_rate: u32,
    /// Native output channel count.
    pub channels: u16,
    /// Explicit WAVE_FORMAT_EXTENSIBLE speaker positions, when selected.
    pub channel_mask: Option<u32>,
    /// PCM reduction policy actually applied to the published artifact.
    pub dither: DitherPolicy,
    /// Actual native mixer workers, zero for an empty mix.
    pub workers_used: usize,
    /// Insertion-ordered exact source bytes and decoder identities. Repeated
    /// cues share the retained source bytes; no input is reopened for receipts.
    pub inputs: Vec<SoundtrackInput>,
    /// Governed external decodes in first-source-use order. Repeated source
    /// paths decode once; native WAV contributes no invocation.
    pub audio_decodes: Vec<InvocationReport>,
    /// Admitted source/process policy. Each decode also obeys the per-source
    /// and remaining cumulative sample ceilings.
    pub ffmpeg_limits: FfmpegLimitsReport,
    /// Actual native typesetting/cache work during scene construction.
    pub typesetting: TypesetSessionReport,
}

/// Execute a native scene and publish its complete soundtrack as PCM WAV.
///
/// The normal scene clock, updater ordering, early completion, cue offsets,
/// gains and background ducking remain authoritative. Skipped intervals are
/// removed using the same timeline mapping as native video; cue tails extend
/// the output past the scene when necessary. A scene with no cues emits
/// digital silence spanning its non-skipped duration.
///
/// No renderer or video encoder is used. PCM sources decode natively; optional
/// governed compressed decoding retains its exact source, tool, invocation
/// and normalized-PCM receipts. The native mixer and create-only publication
/// complete before the receipt is returned. Scene, source and budget failures
/// leave the destination unpublished; existing files survive all failures.
///
/// # Errors
/// Invalid configuration, scene execution, native source decode/mix, budget,
/// or create-only publication errors, preserving their existing typed source.
pub fn render_soundtrack<P: SceneConstruct + ?Sized>(
    program: &mut P,
    options: SoundtrackRenderOptions,
) -> Result<SoundtrackRenderReport, RenderError> {
    render_soundtrack_with_fs(program, options, Arc::new(StdFs))
}

/// [`render_soundtrack`] with an explicit filesystem capability.
///
/// # Errors
/// Returns the same typed errors as [`render_soundtrack`].
pub fn render_soundtrack_with_fs<P: SceneConstruct + ?Sized>(
    program: &mut P,
    options: SoundtrackRenderOptions,
    fs: Arc<dyn FileSystem>,
) -> Result<SoundtrackRenderReport, RenderError> {
    let mixer = options.admitted_mixer()?;
    let decoder_options = options.decoder_options();
    let mut decoder = decoder_options.decoder(&options.config, options.ffmpeg.as_ref())?;
    let ffmpeg_limits = decoder_options.limits_report()?;
    let runtime = RuntimeConfig::from_config(&options.config);
    let typesetting = if options.typeset_cache {
        TexSession::with_cache(&options.config, Arc::clone(&fs), Arc::new(StdClock::new()))
    } else {
        TexSession::memory(options.config.tex.template.clone())
    };
    let mut sink = SoundtrackCapture {
        timeline: SoundtrackTimeline::default(),
        max_frames: options.max_scene_frames,
        captures: 0,
        failure: None,
    };
    let completed = crate::run_scene_with_typography(
        program,
        runtime,
        options.config.determinism.seed,
        &mut sink,
        &typesetting,
        &options.config.text,
        options.typeset_preflight_workers,
    );
    let completed = completed.map_err(|error| {
        // Scene::run preserves authored failures over later cleanup failures.
        // Recover our typed cause only for the integration error we emitted.
        if matches!(&error, crate::Error::Scene(fmn_scene::SceneError::Integration(integration))
            if integration.point() == "native-soundtrack")
            && let Some(failure) = sink.failure.take()
        {
            return failure;
        }
        RenderError::Scene(error)
    })?;
    // Catching a capture error in authored code cannot publish a partial mix.
    if let Some(error) = sink.failure.take() {
        return Err(error);
    }
    let scene = completed.scene();
    sink.observe_time(scene.time().frames(), scene.is_skipping())?;
    let requests = scene.sound_requests();
    let frames = sink.timeline.output_frame(scene.time().frames())?;
    let samples = frames_to_samples(frames, scene.time().fps(), mixer.sample_rate)
        .map_err(RenderError::Sound)?;
    let samples = u64::try_from(samples)
        .map_err(|_| RenderError::InvalidOptions("soundtrack timeline is negative"))?;
    if samples > mixer.max_output_frames {
        return Err(RenderError::Sound(fmn_output::SoundError::OutputTooLong {
            frames: samples,
            max_frames: mixer.max_output_frames,
        }));
    }
    let prepared = PreparedSceneSoundtrack::new_with_limits(
        fs.as_ref(),
        requests,
        &mut decoder,
        mixer,
        Some(&sink.timeline),
        options.preparation,
    )?
    .with_timeline_frames(samples);
    let mix = prepared.mix(options.threads.get())?;
    let artifact = publish_wav_new(
        fs.as_ref(),
        &WavPublicationConfig {
            destination: options.output,
            format: SampleFormat::S16,
            dither: options.dither,
            max_artifact_bytes: options.max_output_bytes,
            profile: None,
        },
        &mix,
    )
    .map_err(RenderError::Sink)?;
    Ok(SoundtrackRenderReport {
        scene: *completed.report(),
        artifact,
        sample_rate: mix.audio.sample_rate,
        channels: mix.audio.channels,
        channel_mask: mix.audio.channel_mask,
        dither: options.dither,
        workers_used: mix.workers_used,
        inputs: prepared.inputs().to_vec(),
        audio_decodes: prepared.invocations(),
        ffmpeg_limits,
        typesetting: completed.typesetting_report().clone(),
    })
}

/// Observe the actual runtime with no alternate animation or audio clock.
struct SoundtrackCapture {
    timeline: SoundtrackTimeline,
    max_frames: u64,
    captures: u64,
    failure: Option<RenderError>,
}

impl SoundtrackCapture {
    fn observe_time(&mut self, frames: i64, skipping: bool) -> Result<(), RenderError> {
        if u64::try_from(frames)
            .ok()
            .is_none_or(|frames| frames > self.max_frames)
        {
            return Err(RenderError::InvalidOptions(
                "scene exceeded max_scene_frames",
            ));
        }
        self.timeline.observe(frames, skipping)
    }

    fn observe_captures(&mut self, count: u64) -> Result<(), RenderError> {
        let frames = self
            .captures
            .checked_add(count)
            .filter(|frames| *frames <= self.max_frames)
            .ok_or(RenderError::InvalidOptions(
                "scene exceeded max_scene_frames",
            ))?;
        self.captures = frames;
        Ok(())
    }

    fn retain_error(&mut self, result: Result<(), RenderError>) -> Result<(), IntegrationError> {
        result.map_err(|error| {
            let message = error.to_string();
            if self.failure.is_none() {
                self.failure = Some(error);
            }
            IntegrationError::new("native-soundtrack", message)
        })
    }
}

impl SceneSink for SoundtrackCapture {
    fn capture_state_required(&self) -> bool {
        false
    }

    fn capture_metadata(
        &mut self,
        _: CaptureReason,
        _: fmn_anim::FrameMetadata,
    ) -> Result<(), IntegrationError> {
        let result = self.observe_captures(1);
        self.retain_error(result)
    }

    fn event(&mut self, event: LifecycleEvent) -> Result<(), IntegrationError> {
        let result = self.observe_time(event.time.frames(), event.skipping);
        self.retain_error(result)
    }

    fn capture(&mut self, _: CaptureReason, _: FramePacket) -> Result<(), IntegrationError> {
        let result = self.observe_captures(1);
        self.retain_error(result)
    }

    fn accepts_pure_segments(&self) -> bool {
        self.failure.is_none()
    }

    fn capture_pure_segment(
        &mut self,
        segment: &fmn_anim::pure_frame::PureSegment,
    ) -> Result<(), IntegrationError> {
        let result = u64::try_from(segment.frame_count())
            .map_err(|_| RenderError::InvalidOptions("pure segment has a negative frame count"))
            .and_then(|count| self.observe_captures(count));
        self.retain_error(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fmn_anim::RationalTime;
    use fmn_codec::{SampleFormat, WavAudio, encode_wav};
    use fmn_output::{AudioDecodeLimits, AudioInputFormat, frames_to_samples};
    use fmn_platform::fs::{FsError, FsNodeKind, VirtualFs};
    use std::path::Path;

    struct NoFileAccess;

    impl FileSystem for NoFileAccess {
        fn node_kind_no_follow(&self, _: &Path) -> Result<Option<FsNodeKind>, FsError> {
            panic!("memory sound accessed the filesystem")
        }
        fn create_dir(&self, _: &Path) -> Result<bool, FsError> {
            panic!("memory sound accessed the filesystem")
        }
        fn read(&self, _: &Path) -> Result<Vec<u8>, FsError> {
            panic!("memory sound accessed the filesystem")
        }
        fn read_bounded(&self, _: &Path, _: usize) -> Result<Vec<u8>, FsError> {
            panic!("memory sound accessed the filesystem")
        }
        fn write_atomic(&self, _: &Path, _: &[u8]) -> Result<(), FsError> {
            panic!("memory sound accessed the filesystem")
        }
        fn create_new(&self, _: &Path, _: &[u8]) -> Result<bool, FsError> {
            panic!("memory sound accessed the filesystem")
        }
        fn remove_file(&self, _: &Path) -> Result<(), FsError> {
            panic!("memory sound accessed the filesystem")
        }
        fn remove_dir_all(&self, _: &Path) -> Result<(), FsError> {
            panic!("memory sound accessed the filesystem")
        }
        fn exists(&self, _: &Path) -> bool {
            panic!("memory sound accessed the filesystem")
        }
        fn list_dir(&self, _: &Path) -> Result<Vec<PathBuf>, FsError> {
            panic!("memory sound accessed the filesystem")
        }
        fn count_dir_entries_bounded(&self, _: &Path, _: usize) -> Result<usize, FsError> {
            panic!("memory sound accessed the filesystem")
        }
    }

    fn config() -> MixerConfig {
        MixerConfig {
            sample_rate: 8,
            channels: 1,
            channel_mask: None,
            max_output_frames: 1_000,
        }
    }

    fn request(path: &str, frame: i64, fps: u32) -> SoundRequest {
        SoundRequest {
            source: SoundSource::File(path.into()),
            time: RationalTime::zero(fps) + frame,
            time_offset: 0.0,
            absolute_time: None,
            gain: None,
            gain_to_background: None,
        }
    }

    fn native_decoder() -> AudioDecoder {
        AudioDecoder::new(AudioDecodeLimits::default(), None).unwrap()
    }

    #[test]
    fn skipped_intervals_rebase_call_sites_without_restarting_time() {
        let mut timeline = SoundtrackTimeline::default();
        for (frame, skipping) in [
            (0, true),
            (12, false),
            (20, true),
            (24, true),
            (30, false),
            (36, false),
        ] {
            timeline.observe(frame, skipping).unwrap();
        }
        assert_eq!(timeline.omitted, [(0, 12), (20, 30)]);
        for (scene, output) in [
            (0, 0),
            (11, 0),
            (12, 0),
            (18, 6),
            (20, 8),
            (25, 8),
            (30, 8),
            (36, 14),
        ] {
            assert_eq!(timeline.output_frame(scene).unwrap(), output);
        }
        assert!(timeline.output_frame(-1).is_err());
        assert!(timeline.output_frame(37).is_err());
        assert!(timeline.observe(35, false).is_err());
        assert_eq!(timeline.output_frame(36).unwrap(), 14);
    }

    #[test]
    fn native_sources_are_snapshotted_and_rebased_before_offset_application() {
        let fs = VirtualFs::new();
        let bytes = encode_wav(1, 8, SampleFormat::F32, &[0.125, 0.25, 0.375, 0.5]);
        fs.insert("/tone.wav", bytes.clone());
        let mut timeline = SoundtrackTimeline::default();
        timeline.observe(0, true).unwrap();
        timeline.observe(4, false).unwrap();
        timeline.observe(10, false).unwrap();
        let mut cue = request("/tone.wav", 6, 8);
        cue.time_offset = -0.125;
        let prepared = PreparedSceneSoundtrack::new(
            &fs,
            &[cue],
            &mut native_decoder(),
            config(),
            Some(&timeline),
        )
        .unwrap()
        .with_timeline_frames(6);
        fs.insert("/tone.wav", b"changed after decode".to_vec());
        let mix = prepared.mix(1).unwrap();
        assert_eq!(mix.audio.samples, [0.0, 0.125, 0.25, 0.375, 0.5, 0.0]);
        assert_eq!(prepared.inputs()[0].bytes.as_ref(), bytes.as_slice());
        assert_eq!(
            prepared.inputs()[0].source,
            SoundSource::File(PathBuf::from("/tone.wav"))
        );
        assert_eq!(prepared.inputs()[0].report.format, AudioInputFormat::Wav);
        assert!(prepared.invocations().is_empty());
    }

    #[test]
    fn absolute_cues_ignore_call_site_float_precision_and_rebase_sample_windows() {
        let fs = VirtualFs::new();
        fs.insert(
            "/absolute.wav",
            encode_wav(1, 8, SampleFormat::F32, &[0.125, 0.25]),
        );
        let mut cue = request("/absolute.wav", 1_i64 << 60, 29);
        cue.absolute_time = Some(SoundTime::Seconds(0.25));
        let prepare = |cue: &SoundRequest, timeline: Option<&SoundtrackTimeline>| {
            PreparedSceneSoundtrack::new(
                &fs,
                std::slice::from_ref(cue),
                &mut native_decoder(),
                config(),
                timeline,
            )
            .unwrap()
            .mix(1)
            .unwrap()
            .audio
            .samples
        };
        assert_eq!(prepare(&cue, None), [0.0, 0.0, 0.125, 0.25]);
        let mut timeline = SoundtrackTimeline::default();
        timeline.observe(0, true).unwrap();
        timeline.observe(2, false).unwrap();
        // The omitted [0, 2/29) interval ends at sample one on the 8 Hz grid.
        assert_eq!(prepare(&cue, Some(&timeline)), [0.0, 0.125, 0.25]);
        cue.absolute_time = Some(SoundTime::Seconds(-0.125));
        assert_eq!(prepare(&cue, Some(&timeline)), [0.25]);
        cue.absolute_time = Some(SoundTime::Seconds(0.0));
        assert_eq!(prepare(&cue, Some(&timeline)), [0.125, 0.25]);
        cue.absolute_time = Some(SoundTime::Seconds(1.0));
        let future = prepare(&cue, Some(&timeline));
        assert_eq!(&future[..7], &[0.0; 7]);
        assert_eq!(&future[7..], &[0.125, 0.25]);
    }

    #[test]
    fn soundtrack_end_reads_frozen_metadata_without_materializing_long_pcm() {
        use fmn_scene::{SoundData, SoundDataLimits};

        let data = SoundData::from_audio(
            &fmn_codec::WavAudio {
                channels: 1,
                channel_mask: None,
                sample_rate: 1,
                format: SampleFormat::F32,
                samples: vec![0.125; 180],
            },
            SoundDataLimits::default(),
        )
        .unwrap();
        let mut cue = request("unused.wav", 1_i64 << 60, 29);
        cue.source = SoundSource::Memory(data);
        cue.absolute_time = Some(SoundTime::Seconds(0.0));
        let mut decoder =
            AudioDecoder::with_boundary_resolver(AudioDecodeLimits::default(), |_| {
                panic!("memory duration resolved an external decoder")
            })
            .unwrap();
        let query = |cues: &[SoundRequest], decoder: &mut AudioDecoder| {
            PreparedSceneSoundtrack::end_frame(
                &NoFileAccess,
                cues,
                decoder,
                MixerConfig::default(),
                4,
            )
            .unwrap()
        };
        assert_eq!(query(&[cue.clone()], &mut decoder), 180 * 48_000);
        cue.absolute_time = Some(SoundTime::Seconds(-30.0));
        assert_eq!(query(&[cue.clone()], &mut decoder), 150 * 48_000);
        cue.absolute_time = Some(SoundTime::Seconds(-200.0));
        assert_eq!(query(&[cue], &mut decoder), 0);
    }

    #[test]
    fn rational_append_preserves_half_sample_ties_on_a_different_output_grid() {
        use fmn_scene::{SoundData, SoundDataLimits};

        let frozen = |rate, samples| {
            SoundSource::Memory(
                SoundData::from_audio(
                    &WavAudio {
                        channels: 1,
                        channel_mask: None,
                        sample_rate: rate,
                        format: SampleFormat::F32,
                        samples,
                    },
                    SoundDataLimits::default(),
                )
                .unwrap(),
            )
        };
        let mut first = request("unused.wav", 1_i64 << 60, 29);
        first.source = frozen(48_000, vec![0.0; 400]);
        first.absolute_time = Some(SoundTime::Rational(RationalTime::zero(48_000)));
        let end = PreparedSceneSoundtrack::end_frame(
            &NoFileAccess,
            std::slice::from_ref(&first),
            &mut native_decoder(),
            MixerConfig::default(),
            2,
        )
        .unwrap();
        assert_eq!(end, 400);
        let mut appended = request("unused.wav", 1_i64 << 60, 29);
        appended.source = frozen(44_100, vec![0.5]);
        appended.absolute_time = Some(SoundTime::Rational(RationalTime::zero(48_000) + 400));
        let mix = |second: &SoundRequest| {
            PreparedSceneSoundtrack::new(
                &NoFileAccess,
                &[first.clone(), second.clone()],
                &mut native_decoder(),
                MixerConfig {
                    sample_rate: 44_100,
                    ..config()
                },
                None,
            )
            .unwrap()
            .mix(1)
            .unwrap()
            .audio
            .samples
        };
        // 400 * 44100 / 48000 = 367.5, so the exact rational tie is sample 368.
        let exact = mix(&appended);
        assert_eq!(exact.len(), 369);
        assert!(exact[..368].iter().all(|&sample| sample == 0.0));
        assert_eq!(exact[368], 0.5);
        // An explicitly authored f64 remains the received value. 1/120 is
        // represented just below the tie, so its existing semantics are 367.
        appended.absolute_time = Some(SoundTime::Seconds(end as f64 / 48_000.0));
        let authored = mix(&appended);
        assert_eq!(authored.len(), 368);
        assert_eq!(authored[367], 0.5);

        // Append selects the canonical 48 kHz writer end, not a deferred
        // per-output concatenation. One 44.1 kHz source frame occupies two
        // 48 kHz writer frames.
        first.source = frozen(44_100, vec![0.0]);
        let end = PreparedSceneSoundtrack::end_frame(
            &NoFileAccess,
            &[first],
            &mut native_decoder(),
            MixerConfig::default(),
            2,
        )
        .unwrap();
        assert_eq!(end, 2);
        assert_eq!(frames_to_samples(end as i64, 48_000, 44_100).unwrap(), 2);
    }

    #[test]
    fn repeated_cues_share_one_snapshot_without_losing_their_placements_or_gains() {
        let fs = VirtualFs::new();
        fs.insert(
            "/repeat.wav",
            encode_wav(1, 8, SampleFormat::F32, &[0.25, 0.5]),
        );
        let first = request("/repeat.wav", 0, 8);
        let mut second = request("/repeat.wav", 3, 8);
        second.gain = Some(-6.020_599_913_279_624);
        let prepared = PreparedSceneSoundtrack::new(
            &fs,
            &[first, second],
            &mut native_decoder(),
            config(),
            None,
        )
        .unwrap();
        assert_eq!(prepared.inputs().len(), 2);
        assert!(Arc::ptr_eq(
            &prepared.inputs()[0].bytes,
            &prepared.inputs()[1].bytes,
        ));
        assert!(Arc::ptr_eq(
            &prepared.inputs()[0].report,
            &prepared.inputs()[1].report,
        ));
        let retained_inputs = prepared.inputs().to_vec();
        assert!(Arc::ptr_eq(
            &prepared.inputs()[0].report,
            &retained_inputs[1].report,
        ));
        assert_eq!(
            prepared.inputs()[0].report.source_digest,
            prepared.inputs()[1].report.source_digest,
        );
        let mixed = prepared.mix(2).unwrap();
        assert_eq!(mixed.cues_mixed, 2);
        assert_eq!(mixed.audio.samples, [0.25, 0.5, 0.0, 0.125, 0.25]);
        assert!(prepared.invocations().is_empty());
    }

    #[test]
    fn memory_sound_uses_no_files_or_processes_and_shares_decodes_by_content() {
        use fmn_scene::{SoundData, SoundDataLimits};
        let mut pcm = WavAudio {
            channels: 1,
            channel_mask: None,
            sample_rate: 8,
            format: SampleFormat::F32,
            samples: vec![0.125, 0.25, 0.375, 0.5],
        };
        let first = SoundData::from_audio(&pcm, SoundDataLimits::default()).unwrap();
        let repeated = SoundData::from_audio(&pcm, SoundDataLimits::default()).unwrap();
        assert!(!Arc::ptr_eq(first.bytes(), repeated.bytes()));
        let mut cues = [request("unused", 0, 8), request("unused", 4, 8)];
        cues[0].source = SoundSource::Memory(first.clone());
        cues[0].time_offset = -0.125;
        cues[1].source = SoundSource::Memory(repeated);
        cues[1].gain = Some(-6.020_599_913_279_624);
        pcm.samples.fill(1.0);
        let limits = SoundtrackPreparationLimits {
            max_cues: 2,
            max_source_bytes: first.bytes().len(),
            max_decoded_samples: 4,
            max_prepared_samples: 8,
        };
        let prepare = |limits| {
            let mut decoder =
                AudioDecoder::with_boundary_resolver(AudioDecodeLimits::default(), |_| {
                    panic!("memory PCM resolved an external decoder")
                })
                .unwrap();
            PreparedSceneSoundtrack::new_with_limits(
                &NoFileAccess,
                &cues,
                &mut decoder,
                config(),
                None,
                limits,
            )
        };
        let prepared = prepare(limits).unwrap();
        assert!(Arc::ptr_eq(first.bytes(), &prepared.inputs()[0].bytes));
        assert!(Arc::ptr_eq(
            &prepared.inputs()[0].bytes,
            &prepared.inputs()[1].bytes
        ));
        assert!(Arc::ptr_eq(
            &prepared.inputs()[0].report,
            &prepared.inputs()[1].report
        ));
        assert_eq!(prepared.inputs()[0].report.source_digest, first.digest());
        assert_eq!(prepared.inputs()[0].source.file_path(), None);
        assert_eq!(prepared.inputs()[0].source.kind(), "memory-wav");
        for workers in [1, 4, 16] {
            assert_eq!(
                prepared.mix(workers).unwrap().audio.samples,
                [0.25, 0.375, 0.5, 0.0, 0.0625, 0.125, 0.1875, 0.25]
            );
        }
        assert!(prepared.invocations().is_empty());
        assert!(matches!(
            prepare(SoundtrackPreparationLimits {
                max_source_bytes: first.bytes().len() - 1,
                ..limits
            }),
            Err(RenderError::InvalidOptions(
                "soundtrack source-byte budget exceeded"
            ))
        ));
        assert!(matches!(
            prepare(SoundtrackPreparationLimits {
                max_decoded_samples: 3,
                ..limits
            }),
            Err(RenderError::SoundDecode {
                source: Some(source),
                error: fmn_output::AudioDecodeError::Native(fmn_codec::WavError::TooLarge { .. }),
            }) if matches!(source.as_ref(), fmn_scene::SoundSourceKey::Memory(_))
        ));
        assert!(matches!(
            prepare(SoundtrackPreparationLimits {
                max_prepared_samples: 7,
                ..limits
            }),
            Err(RenderError::InvalidOptions(
                "soundtrack prepared-sample budget exceeded"
            ))
        ));
    }

    #[test]
    fn memory_uri_cannot_alias_an_authored_file_name() {
        use fmn_scene::{SoundData, SoundDataLimits};
        let data = SoundData::from_wav_bytes(
            &encode_wav(1, 8, SampleFormat::F32, &[0.125, 0.25]),
            SoundDataLimits::default(),
        )
        .unwrap();
        let source = SoundSource::Memory(data);
        let name = source.identity().into_owned();
        let fs = VirtualFs::new();
        fs.insert(&name, encode_wav(1, 8, SampleFormat::F32, &[0.25, 0.5]));
        let mut memory = request("unused", 0, 8);
        memory.source = source;
        let file = request(&name, 0, 8);
        assert_ne!(memory.source.key(), file.source.key());
        let prepared = PreparedSceneSoundtrack::new(
            &fs,
            &[memory, file],
            &mut native_decoder(),
            config(),
            None,
        )
        .unwrap();
        assert_eq!(prepared.mix(1).unwrap().audio.samples, [0.375, 0.75]);
        assert_eq!(prepared.inputs()[0].source.file_path(), None);
        assert_eq!(
            prepared.inputs()[1].source.file_path(),
            Some(Path::new(&name))
        );
    }

    #[test]
    fn rational_windows_preserve_resampling_ducking_and_whole_mix_samples() {
        let fs = VirtualFs::new();
        fs.insert(
            "/background.wav",
            encode_wav(1, 8, SampleFormat::F32, &[0.25; 16]),
        );
        fs.insert(
            "/foreground.wav",
            encode_wav(1, 11, SampleFormat::F32, &[0.125; 11]),
        );
        let background = request("/background.wav", 0, 29);
        let mut foreground = request("/foreground.wav", 4, 29);
        foreground.time_offset = -0.125;
        foreground.gain = Some(-3.0);
        foreground.gain_to_background = Some(-6.0);
        let prepared = PreparedSceneSoundtrack::new(
            &fs,
            &[background, foreground],
            &mut native_decoder(),
            MixerConfig {
                sample_rate: 48,
                ..config()
            },
            None,
        )
        .unwrap()
        .with_timeline_frames(16);
        let whole = prepared.mix(1).unwrap();
        let mut direct = SoundMixer::new(MixerConfig {
            sample_rate: 48,
            ..config()
        })
        .unwrap();
        direct
            .add(SoundCue::new(
                WavAudio {
                    channels: 1,
                    channel_mask: None,
                    sample_rate: 8,
                    format: SampleFormat::F32,
                    samples: vec![0.25; 16],
                },
                0,
                29,
            ))
            .unwrap();
        direct
            .add(SoundCue {
                audio: WavAudio {
                    channels: 1,
                    channel_mask: None,
                    sample_rate: 11,
                    format: SampleFormat::F32,
                    samples: vec![0.125; 11],
                },
                frame: 4,
                fps: 29,
                time_offset: -0.125,
                gain: Some(-3.0),
                gain_to_background: Some(-6.0),
            })
            .unwrap();
        assert_eq!(whole.audio.samples, direct.mix(1).unwrap().audio.samples);
        let boundaries =
            [0, 4, 8, 12, 16].map(|frame| frames_to_samples(frame, 29, 48).unwrap() as u64);
        let mut concatenated = Vec::new();
        for range in boundaries.windows(2) {
            let clip = prepared
                .mix_window(range[0], range[1] - range[0], 4)
                .unwrap();
            assert_eq!(clip.audio.samples.len() as u64, range[1] - range[0]);
            concatenated.extend(clip.audio.samples);
        }
        assert_eq!(concatenated, whole.audio.samples[..boundaries[4] as usize]);
        assert_eq!(prepared.inputs().len(), 2);
    }

    #[test]
    fn negative_offsets_clip_source_phase_and_windows_never_extend_to_a_tail() {
        let fs = VirtualFs::new();
        fs.insert(
            "/tone.wav",
            encode_wav(1, 8, SampleFormat::F32, &[0.125, 0.25, 0.375, 0.5]),
        );
        let mut cue = request("/tone.wav", 0, 8);
        cue.time_offset = -0.125;
        let prepared =
            PreparedSceneSoundtrack::new(&fs, &[cue], &mut native_decoder(), config(), None)
                .unwrap()
                .with_timeline_frames(20);
        assert_eq!(
            prepared.mix_window(0, 2, 1).unwrap().audio.samples,
            [0.25, 0.375]
        );
        assert!(
            prepared
                .mix_window(3, 0, 1)
                .unwrap()
                .audio
                .samples
                .is_empty()
        );
        assert_eq!(
            prepared.mix_window(3, 2, 1).unwrap().audio.samples,
            [0.0, 0.0]
        );
    }

    #[test]
    fn resource_and_asset_failures_keep_their_native_error_types() {
        let fs = VirtualFs::new();
        assert!(matches!(
            PreparedSceneSoundtrack::new(&fs, &[request("/missing.wav", 0, 8)], &mut native_decoder(), config(), None),
            Err(RenderError::SoundAsset { path, .. }) if path.as_path() == std::path::Path::new("/missing.wav")
        ));
        fs.insert("/invalid.wav", b"invalid media".to_vec());
        assert!(matches!(
            PreparedSceneSoundtrack::new(&fs, &[request("/invalid.wav", 0, 8)], &mut native_decoder(), config(), None),
            Err(RenderError::SoundDecode { source: Some(source), .. })
                if matches!(source.as_ref(), fmn_scene::SoundSourceKey::File(path) if path.as_path() == Path::new("/invalid.wav"))
        ));
        let prepared =
            PreparedSceneSoundtrack::new(&fs, &[], &mut native_decoder(), config(), None).unwrap();
        assert_eq!(
            prepared.mix_window(3, 2, 1).unwrap().audio.samples,
            [0.0, 0.0]
        );
        assert!(prepared.mix_window(u64::MAX, 1, 1).is_err());
        assert!(prepared.mix_window(999, 2, 1).is_err());
        assert!(prepared.mix(0).is_err());
        assert!(prepared.with_timeline_frames(1_001).mix(1).is_err());
    }
}
