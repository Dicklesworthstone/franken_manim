//! Deterministic WAV/PCM mixing (§14.5, fm-0m7, BN-14).
//!
//! The mixer consumes [`WavAudio`] buffers in the native decoder's normalized
//! representation. Mono is duplicated to stereo; stereo is averaged to mono.
//! Explicit supported surround layouts are downmixed to stereo in speaker-mask order:
//! front left/right are unity, center and the corresponding back/side speakers
//! contribute 1/sqrt(2), back center contributes 0.5 to each side, and LFE is
//! omitted. Mono averages that stereo result. Surround output preserves matching
//! speakers, including LFE, at unity. Mono goes to front center when available,
//! otherwise to both front speakers; stereo stays at the front. A missing center
//! folds to the fronts at 1/sqrt(2). Missing back speakers fold to back center at
//! 1/sqrt(2), or substitute their same-side side speaker at unity; missing side
//! speakers substitute the corresponding back speaker at unity, or fold to back
//! center at 1/sqrt(2). With neither destination, they fold to the same-side front
//! at 1/sqrt(2). A missing back center splits across the back pair, or the side
//! pair, at 1/sqrt(2), otherwise across the fronts at 0.5. LFE is omitted only
//! when the target has no LFE; no bass is synthesized. Unfed speakers are silent.
//! No layout is guessed, and no
//! intermediate normalization, clipping, or quantization changes gain.
//! Sample-rate conversion uses
//! [`RESAMPLER_NAME`]: a 64-tap Blackman-windowed sinc evaluated from an exact
//! output-index/input-rate ratio, never a cumulative phase accumulator. Its
//! public quality contract is ≤0.1 dB passband loss through 80% of the lower
//! Nyquist frequency and at least 60 dB rejection from 150% of that Nyquist
//! frequency onward. The acceptance tests measure both bounds.
//!
//! Cues are mixed in `add` order. For every output sample, each cue first
//! applies `gain_to_background` to the already-mixed value during its active
//! interval, then adds its own sample after `gain`; both values are dB, matching
//! the Reference. Parallel work splits only the output timeline, so every
//! sample observes that same cue order at every thread count.
//! The scalar oracle walks samples first and cues second. The compiled route
//! transposes only those independent loops: cues remain in insertion order,
//! while each cue visits its active sample interval once. Governed v3/v4/NEON
//! artifacts use 4/8/2 `std::simd` lanes respectively; the portable artifact
//! keeps the overlap-aware scalar kernel. No route performs a horizontal
//! floating-point reduction, so lane width cannot reassociate a mix.
//!
//! ## Build-tier result
//!
//! fm-4wt.7 measured seven fully overlapping stereo cues, including output
//! allocation, final clamping, and narrowing, on an AMD EPYC 7282. Times are
//! medians from libtest's optimized benchmark harness:
//!
//! | stereo frames | portable scalar | portable compiled | v3 scalar | v3 compiled |
//! |---:|---:|---:|---:|---:|
//! | 4 | 167.58 ns | 119.07 ns | 190.76 ns | 124.55 ns |
//! | 256 | 7.105 µs | 1.945 µs | 7.998 µs | 1.356 µs |
//! | 4,096 | 116.15 µs | 28.63 µs | 128.20 µs | 22.96 µs |
//! | 65,536 | 1.879 ms | 0.487 ms | 2.050 ms | 0.424 ms |
//!
//! The weekly v4 artifact was also measured on a real 16-vCPU AMD EPYC Genoa
//! worker:
//!
//! | stereo frames | v4 scalar | v4 compiled |
//! |---:|---:|---:|
//! | 4 | 124.62 ns | 74.91 ns |
//! | 256 | 5.867 µs | 1.195 µs |
//! | 4,096 | 95.564 µs | 21.857 µs |
//! | 65,536 | 1.512 ms | 0.373 ms |
//!
//! Two interleaved samples were below break-even; eight were the first measured
//! profitable size, so shorter chunks stay on the scalar oracle. At 4,096
//! frames, overlap-aware traversal is 4.1× faster on portable and the v3 SIMD
//! route is 5.6× faster than its scalar oracle (and 1.25× faster than portable
//! compiled); v4 is 4.37× faster than its same-host scalar oracle. The NEON
//! artifact executes its identity suite through aarch64 emulation, whose timing
//! is deliberately not presented as hardware performance. The 64-tap resampler
//! stays scalar: its tap sum and weight sum are fixed-order reductions, and
//! vector-width horizontal sums would violate the certified association rule.
//! SIMD is only across output samples whose arithmetic histories are
//! independent.
//!
//! Placement converts `(frame, fps)` to the nearest sample by exact integer
//! arithmetic, with ties away from zero. A user `time_offset` is converted from
//! the exact value of its input `f64` by the same rule. Negative starts clip
//! against sample zero; positive ends extend the mix. Final samples clamp to
//! `[-1, 1]`, and [`MixReport::clipped_samples`] is the warning counter.

use std::fmt;

use fmn_codec::{ChannelLayout, SampleFormat, WavAudio, WavError, encode_wav_with_layout};
use fmn_platform::topology::SimdTier;

// A standalone fmn-output build must reject the same improvised x86 feature
// subsets as the renderer. ADR-0016 admits only SUITE.lock's exact artifacts.
#[cfg(all(
    target_arch = "x86_64",
    any(
        target_feature = "avx2",
        target_feature = "bmi2",
        target_feature = "fma",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "avx512dq",
        target_feature = "avx512vl"
    ),
    not(any(
        all(
            target_feature = "avx2",
            target_feature = "bmi2",
            target_feature = "fma",
            not(target_feature = "avx512f")
        ),
        all(
            target_feature = "avx512f",
            target_feature = "avx512bw",
            target_feature = "avx512dq",
            target_feature = "avx512vl"
        )
    ))
))]
compile_error!(
    "unsupported partial x86 SIMD tier; use SUITE.lock's portable, x86-64-v3, or x86-64-v4 flags"
);

/// The stable name recorded in documentation and provenance for sample-rate
/// conversion.
pub const RESAMPLER_NAME: &str = "blackman-windowed-sinc-64";

const RESAMPLER_RADIUS: i64 = 32;
const RESAMPLER_TAPS: usize = (2 * RESAMPLER_RADIUS) as usize;
// Exact rational phases cover common audio-rate pairs (e.g. 2 for 24→48 kHz,
// 160 for 44.1→48 kHz). Bound coefficient storage to 1 MiB per conversion;
// unusual coprime rates keep the direct scalar evaluator.
const MAX_RESAMPLER_PHASES: usize = 2_048;
const DEFAULT_SAMPLE_RATE: u32 = 48_000;
const DEFAULT_CHANNELS: u16 = 2;
const DEFAULT_MAX_OUTPUT_FRAMES: u64 = 48_000_u64 * 60 * 60;
const MAX_MIX_THREADS: usize = 1_024;
const MAX_CHANNELS: usize = 8;
const FRONT_LEFT: u32 = 0x0001;
const FRONT_RIGHT: u32 = 0x0002;
const FRONT_CENTER: u32 = 0x0004;
const LFE: u32 = 0x0008;
const BACK_LEFT: u32 = 0x0010;
const BACK_RIGHT: u32 = 0x0020;
const BACK_CENTER: u32 = 0x0100;
const SIDE_LEFT: u32 = 0x0200;
const SIDE_RIGHT: u32 = 0x0400;
// WAVE_FORMAT_EXTENSIBLE interleaves in ascending set-bit order. There are
// nine recognized positions, but at most eight are active in a supported layout.
const SPEAKERS: [u32; 9] = [
    FRONT_LEFT,
    FRONT_RIGHT,
    FRONT_CENTER,
    LFE,
    BACK_LEFT,
    BACK_RIGHT,
    BACK_CENTER,
    SIDE_LEFT,
    SIDE_RIGHT,
];
const DB_DIVISOR: f64 = 20.0;
const S16_STEP: f64 = 1.0 / 32_768.0;
// The portable benchmark crosses over between two and eight interleaved
// samples. Keep the scalar oracle below the first measured profitable size.
const MIX_OVERLAP_BREAK_EVEN_SAMPLES: usize = 8;

/// The SUITE.lock build tier compiled into this artifact.
pub const COMPILED_MIX_TIER: SimdTier = if cfg!(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "avx512dq",
    target_feature = "avx512vl"
)) {
    SimdTier::X86_64V4
} else if cfg!(all(
    target_arch = "x86_64",
    target_feature = "avx2",
    target_feature = "bmi2",
    target_feature = "fma"
)) {
    SimdTier::X86_64V3
} else if cfg!(all(target_arch = "aarch64", target_feature = "neon")) {
    SimdTier::Aarch64Neon
} else {
    SimdTier::Portable
};

/// Maximum independent floating-point lanes used by the compiled mixer route.
///
/// Chunks shorter than the measured break-even remain on the scalar oracle.
pub const COMPILED_MIX_LANES: usize = match COMPILED_MIX_TIER {
    SimdTier::Portable => 1,
    SimdTier::X86_64V3 => 4,
    SimdTier::X86_64V4 => 8,
    SimdTier::Aarch64Neon => 2,
};

/// Select the scalar oracle or this artifact's one compiled build-tier route.
///
/// There is deliberately no runtime ISA detection. W11 selects an artifact;
/// this enum only lets the Gauntlet compare that artifact with the scalar
/// definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MixKernel {
    /// Sample-major scalar definition.
    Scalar,
    /// Overlap-aware route compiled for [`COMPILED_MIX_TIER`].
    Compiled,
}

impl MixKernel {
    /// Both routes every artifact must test.
    pub const ALL: &'static [Self] = &[Self::Scalar, Self::Compiled];

    /// Stable provenance name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Scalar => "scalar",
            Self::Compiled => COMPILED_MIX_TIER.name(),
        }
    }

    /// Maximum independent floating-point lanes used by this route.
    ///
    /// The compiled route may retain the scalar oracle for short chunks.
    #[must_use]
    pub const fn lanes(self) -> usize {
        match self {
            Self::Scalar => 1,
            Self::Compiled => COMPILED_MIX_LANES,
        }
    }
}

/// Typed sound-mixer refusals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SoundError {
    /// A mixer or cue parameter is structurally invalid.
    InvalidConfig(&'static str),
    /// Multichannel output needs a supported explicit speaker mask.
    UnsupportedChannels {
        /// Refused channel count.
        channels: u16,
    },
    /// Input or output speaker positions are ambiguous or unsupported.
    UnsupportedChannelLayout {
        /// Refused channel count.
        channels: u16,
        /// Explicit speaker mask, or unspecified positions.
        channel_mask: Option<u32>,
    },
    /// Interleaved sample storage does not contain whole frames.
    MisalignedSamples {
        /// Channel count used for the alignment check.
        channels: u16,
        /// Total interleaved samples.
        samples: usize,
    },
    /// An input sample is NaN or infinite.
    NonFiniteSample {
        /// Interleaved sample index.
        index: usize,
    },
    /// Finite inputs produced an indeterminate NaN during accumulation.
    IndeterminateMixSample {
        /// Interleaved output sample index.
        index: usize,
    },
    /// A dB parameter is NaN, infinite, or converts outside finite amplitude.
    InvalidGain {
        /// Stable parameter name.
        parameter: &'static str,
    },
    /// Exact frame/offset conversion cannot fit the signed sample timeline.
    PlacementOutOfRange,
    /// Resampling or channel conversion would exceed addressable storage.
    SampleCountOverflow,
    /// A cue would extend the positive timeline beyond the configured budget.
    OutputTooLong {
        /// Required output frames.
        frames: u64,
        /// Configured limit.
        max_frames: u64,
    },
    /// Thread count zero has no execution meaning.
    ZeroThreads,
    /// A hostile thread count is refused before spawning.
    TooManyThreads {
        /// Requested workers.
        requested: usize,
        /// Hard process-local limit.
        max: usize,
    },
    /// A scoped worker panicked while writing its disjoint sample range.
    WorkerPanicked,
    /// Native certified output is s16 or f32 WAV.
    UnsupportedOutputFormat {
        /// Refused format.
        format: SampleFormat,
    },
    /// Dither only has meaning when reducing to integer PCM.
    DitherOnFloatOutput,
    /// The mixed artifact cannot be represented by the native WAV container.
    Wav(WavError),
}

impl fmt::Display for SoundError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(message) => write!(f, "invalid sound configuration: {message}"),
            Self::UnsupportedChannels { channels } => {
                write!(
                    f,
                    "unsupported {channels}-channel output without an explicit supported speaker mask"
                )
            }
            Self::UnsupportedChannelLayout {
                channels,
                channel_mask,
            } => write!(
                f,
                "unsupported speaker layout: {channels} channels, mask {channel_mask:?}; multichannel audio requires a supported explicit speaker mask"
            ),
            Self::MisalignedSamples { channels, samples } => write!(
                f,
                "{samples} interleaved samples do not form whole {channels}-channel frames"
            ),
            Self::NonFiniteSample { index } => {
                write!(f, "audio sample {index} is NaN or infinite")
            }
            Self::IndeterminateMixSample { index } => {
                write!(
                    f,
                    "mixed audio sample {index} became NaN during accumulation"
                )
            }
            Self::InvalidGain { parameter } => {
                write!(f, "{parameter} must be finite and yield finite amplitude")
            }
            Self::PlacementOutOfRange => {
                f.write_str("sound placement is outside the signed sample timeline")
            }
            Self::SampleCountOverflow => {
                f.write_str("sound sample count exceeds addressable storage")
            }
            Self::OutputTooLong { frames, max_frames } => write!(
                f,
                "sound mix needs {frames} frames, exceeding the {max_frames}-frame budget"
            ),
            Self::ZeroThreads => f.write_str("sound mixer thread count must be nonzero"),
            Self::TooManyThreads { requested, max } => write!(
                f,
                "sound mixer requested {requested} threads, exceeding the {max}-thread limit"
            ),
            Self::WorkerPanicked => f.write_str("sound mixer worker panicked"),
            Self::UnsupportedOutputFormat { format } => {
                write!(f, "sound WAV output does not support {format:?}")
            }
            Self::DitherOnFloatOutput => f.write_str("dither is only valid for integer PCM output"),
            Self::Wav(error) => write!(f, "sound WAV output: {error}"),
        }
    }
}

impl std::error::Error for SoundError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Wav(error) => Some(error),
            _ => None,
        }
    }
}

/// Output matrix and resource budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MixerConfig {
    /// Output sample rate.
    pub sample_rate: u32,
    /// Output channel count. Three or more channels require an explicit mask.
    pub channels: u16,
    /// WAVE_FORMAT_EXTENSIBLE output speaker mask, in ascending speaker-bit order.
    ///
    /// `None` retains the legacy mono/stereo WAV header and byte representation.
    /// Use [`Self::with_channel_layout`] to select a supported explicit layout.
    pub channel_mask: Option<u32>,
    /// Maximum frames in any prepared cue and in the positive output timeline.
    pub max_output_frames: u64,
}

impl Default for MixerConfig {
    fn default() -> Self {
        Self {
            sample_rate: DEFAULT_SAMPLE_RATE,
            channels: DEFAULT_CHANNELS,
            channel_mask: None,
            max_output_frames: DEFAULT_MAX_OUTPUT_FRAMES,
        }
    }
}

impl MixerConfig {
    /// Select the output speakers and record their explicit WAV channel mask.
    #[must_use]
    pub const fn with_channel_layout(mut self, layout: ChannelLayout) -> Self {
        self.channels = layout.channels();
        self.channel_mask = Some(layout.mask());
        self
    }

    /// Resolve the output speakers without guessing a multichannel layout.
    ///
    /// # Errors
    /// Refuses unsupported channel counts, missing surround masks, and masks
    /// that do not agree with the channel count.
    pub fn channel_layout(self) -> Result<ChannelLayout, SoundError> {
        ChannelLayout::from_mask(self.channels, self.channel_mask).map_err(|_| {
            if self.channel_mask.is_none() && !matches!(self.channels, 1 | 2) {
                SoundError::UnsupportedChannels {
                    channels: self.channels,
                }
            } else {
                SoundError::UnsupportedChannelLayout {
                    channels: self.channels,
                    channel_mask: self.channel_mask,
                }
            }
        })
    }

    fn validate(self) -> Result<Self, SoundError> {
        if self.sample_rate == 0 {
            return Err(SoundError::InvalidConfig("sample_rate must be nonzero"));
        }
        self.channel_layout()?;
        if self.max_output_frames == 0 {
            return Err(SoundError::InvalidConfig(
                "max_output_frames must be nonzero",
            ));
        }
        let addressable = u64::try_from(usize::MAX).unwrap_or(u64::MAX);
        let max_by_samples = addressable / u64::from(self.channels);
        if self.max_output_frames > max_by_samples || self.max_output_frames > i64::MAX as u64 {
            return Err(SoundError::InvalidConfig(
                "max_output_frames exceeds the signed addressable timeline",
            ));
        }
        Ok(self)
    }
}

/// One ordered source to place on the output timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct SoundCue {
    /// Decoded native PCM.
    pub audio: WavAudio,
    /// Exact Scene frame at which `add_sound` was called.
    pub frame: i64,
    /// Scene frame-grid denominator.
    pub fps: u32,
    /// Reference-compatible relative offset in seconds.
    pub time_offset: f64,
    /// Foreground gain in dB.
    pub gain: Option<f64>,
    /// Background gain in dB during this cue's active interval.
    pub gain_to_background: Option<f64>,
}

impl SoundCue {
    /// A cue at an exact frame-grid time with zero offset and unity gain.
    #[must_use]
    pub fn new(audio: WavAudio, frame: i64, fps: u32) -> Self {
        Self {
            audio,
            frame,
            fps,
            time_offset: 0.0,
            gain: None,
            gain_to_background: None,
        }
    }
}

#[derive(Debug)]
struct PreparedCue {
    start: i64,
    frames: usize,
    samples: Vec<f64>,
    gain: f64,
    background_gain: Option<f64>,
}

struct OverlapSlices<'output, 'cue> {
    destination: &'output mut [f64],
    source: &'cue [f64],
}

/// Dither policy for bit-depth reduction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DitherPolicy {
    /// Certified default: no dither.
    None,
    /// Deterministic TPDF with two counter-derived uniforms per sample.
    Tpdf {
        /// Content/provenance seed. Sample index, not worker schedule, advances
        /// the sequence.
        seed: u64,
    },
}

/// Mixed normalized PCM plus explicit warning/provenance counters.
#[derive(Debug, Clone, PartialEq)]
pub struct MixReport {
    /// Interleaved f32 output after the defined clamp.
    pub audio: WavAudio,
    /// Number of samples that exceeded `[-1, 1]` before clamping.
    pub clipped_samples: u64,
    /// Number of cues consumed in their insertion order.
    pub cues_mixed: usize,
    /// Actual disjoint timeline workers used (zero for an empty mix).
    pub workers_used: usize,
    /// Arithmetic route used by this report.
    pub kernel: MixKernel,
}

impl MixReport {
    /// Encode this report as native WAV with the declared reduction policy.
    ///
    /// # Errors
    /// [`SoundError::UnsupportedOutputFormat`] for formats other than s16/f32,
    /// [`SoundError::DitherOnFloatOutput`] when dither is requested for f32,
    /// or [`SoundError::Wav`] when the artifact exceeds native WAV limits.
    pub fn wav_bytes(
        &self,
        format: SampleFormat,
        dither: DitherPolicy,
    ) -> Result<Vec<u8>, SoundError> {
        validate_audio(&self.audio)?;
        match (format, dither) {
            (SampleFormat::F32 | SampleFormat::S16, DitherPolicy::None) => {
                encode_wav_with_layout(&self.audio, format).map_err(SoundError::Wav)
            }
            (SampleFormat::F32, DitherPolicy::Tpdf { .. }) => Err(SoundError::DitherOnFloatOutput),
            (SampleFormat::S16, DitherPolicy::Tpdf { seed }) => {
                let mut reduced = self.audio.clone();
                for (index, sample) in reduced.samples.iter_mut().enumerate() {
                    let counter =
                        u64::try_from(index).map_err(|_| SoundError::SampleCountOverflow)?;
                    let noise = tpdf(seed, counter) * S16_STEP;
                    *sample = (f64::from(*sample) + noise).clamp(-1.0, 1.0) as f32;
                }
                encode_wav_with_layout(&reduced, format).map_err(SoundError::Wav)
            }
            (format, _) => Err(SoundError::UnsupportedOutputFormat { format }),
        }
    }
}

/// An insertion-ordered deterministic sound timeline.
#[derive(Debug)]
pub struct SoundMixer {
    config: MixerConfig,
    cues: Vec<PreparedCue>,
    /// Digital-silence floor for the mixed timeline, in output frames.
    min_timeline_frames: u64,
}

impl SoundMixer {
    /// Construct an empty timeline.
    ///
    /// # Errors
    /// Invalid sample rate, channel matrix, or allocation budget.
    pub fn new(config: MixerConfig) -> Result<Self, SoundError> {
        Ok(Self {
            config: config.validate()?,
            cues: Vec::new(),
            min_timeline_frames: 0,
        })
    }

    /// Extend the mixed timeline to at least this many output frames with
    /// digital silence.
    ///
    /// Composition roots pass the scene duration so the published soundtrack
    /// spans the whole picture timeline even when the last cue ends earlier.
    /// The floor counts against [`MixerConfig::max_output_frames`]: a floor
    /// beyond the budget is a [`SoundError::OutputTooLong`] refusal, never a
    /// silent allocation.
    #[must_use]
    pub fn with_timeline_frames(mut self, frames: u64) -> Self {
        self.min_timeline_frames = frames;
        self
    }

    /// Resolved output configuration.
    #[must_use]
    pub const fn config(&self) -> MixerConfig {
        self.config
    }

    /// Number of insertion-ordered cues.
    #[must_use]
    pub fn len(&self) -> usize {
        self.cues.len()
    }

    /// Whether no cues have been added.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cues.is_empty()
    }

    /// Query a cue's positive timeline end from validated source metadata,
    /// without mapping channels, resampling PCM or allocating a mixed waveform.
    /// Empty sources and sources ending before sample zero contribute no time.
    /// This uses exactly the placement and duration policy of [`Self::add`].
    ///
    /// # Errors
    /// Invalid source/frame rates, non-finite offsets, placement overflow or
    /// the same output-frame budget refusal as [`Self::add`].
    pub fn cue_end_frame(
        &self,
        input_frames: usize,
        input_rate: u32,
        frame: i64,
        fps: u32,
        time_offset: f64,
    ) -> Result<u64, SoundError> {
        let (start, frames) = cue_placement(
            self.config,
            input_frames,
            input_rate,
            frame,
            fps,
            time_offset,
        )?;
        if frames == 0 {
            return Ok(0);
        }
        let end = i128::from(start)
            + i128::try_from(frames).map_err(|_| SoundError::SampleCountOverflow)?;
        u64::try_from(end.max(0)).map_err(|_| SoundError::SampleCountOverflow)
    }

    /// Validate, map, resample, and append one cue.
    ///
    /// Resampling occurs once, before any timeline workers are selected; the
    /// worker count therefore cannot influence coefficients or source phase.
    ///
    /// # Errors
    /// Every malformed-input, placement, and resource refusal in
    /// [`SoundError`].
    pub fn add(&mut self, cue: SoundCue) -> Result<&mut Self, SoundError> {
        validate_audio(&cue.audio)?;
        if cue.fps == 0 {
            return Err(SoundError::InvalidConfig("cue fps must be nonzero"));
        }
        let gain = db_amplitude(cue.gain, "gain")?;
        let background_gain = db_amplitude_optional(cue.gain_to_background, "gain_to_background")?;
        let input_frames = cue.audio.samples.len() / usize::from(cue.audio.channels);
        let (start, frames) = cue_placement(
            self.config,
            input_frames,
            cue.audio.sample_rate,
            cue.frame,
            cue.fps,
            cue.time_offset,
        )?;
        let mapped = map_channels(&cue.audio, self.config.channel_layout()?)?;
        let samples = if cue.audio.sample_rate == self.config.sample_rate {
            mapped
        } else {
            resample(
                &mapped,
                self.config.channels,
                cue.audio.sample_rate,
                self.config.sample_rate,
            )?
        };

        self.cues.push(PreparedCue {
            start,
            frames,
            samples,
            gain,
            background_gain,
        });
        Ok(self)
    }

    /// Mix the complete timeline with disjoint output-range workers.
    ///
    /// # Errors
    /// An invalid worker count, worker panic, or indeterminate accumulated
    /// sample.
    pub fn mix(&self, threads: usize) -> Result<MixReport, SoundError> {
        self.mix_with_kernel(threads, MixKernel::Compiled)
    }

    /// Mix with an explicitly selected scalar-or-compiled kernel.
    ///
    /// This is the Gauntlet boundary for lane-count equivalence. Production
    /// callers ordinarily use [`Self::mix`], which selects the compiled route.
    ///
    /// # Errors
    /// An invalid worker count, worker panic, or indeterminate accumulated
    /// sample.
    pub fn mix_with_kernel(
        &self,
        threads: usize,
        kernel: MixKernel,
    ) -> Result<MixReport, SoundError> {
        let cue_end_frames = self
            .cues
            .iter()
            .filter_map(|cue| {
                let end = i128::from(cue.start) + cue.frames as i128;
                (cue.frames > 0 && end > 0).then_some(end)
            })
            .max()
            .unwrap_or(0);
        let timeline_frames = cue_end_frames.max(i128::from(self.min_timeline_frames));
        if timeline_frames > i128::from(self.config.max_output_frames) {
            let required =
                u64::try_from(timeline_frames).map_err(|_| SoundError::SampleCountOverflow)?;
            return Err(SoundError::OutputTooLong {
                frames: required,
                max_frames: self.config.max_output_frames,
            });
        }
        self.mix_window_with_kernel(
            0,
            u64::try_from(timeline_frames).map_err(|_| SoundError::SampleCountOverflow)?,
            threads,
            kernel,
        )
    }

    /// Mix exactly a half-open window of the absolute output-sample timeline.
    ///
    /// `start` and `frames` count sample frames, not interleaved samples or
    /// scene frames. Cues retain their original placement and resampling phase;
    /// samples are identical to that interval of a complete mix, with silence
    /// beyond the last cue. No elapsed prefix or future tail is allocated.
    /// The timeline floor from [`Self::with_timeline_frames`] does not expand
    /// an explicitly requested window. Both its end and its length remain
    /// subject to the configured timeline budget.
    ///
    /// # Errors
    /// An overflowing or oversized window, invalid worker count, worker panic,
    /// or indeterminate accumulated sample.
    pub fn mix_window(
        &self,
        start: u64,
        frames: u64,
        threads: usize,
    ) -> Result<MixReport, SoundError> {
        self.mix_window_with_kernel(start, frames, threads, MixKernel::Compiled)
    }

    /// Explicit-kernel window mixing for scalar/build-tier equivalence tests.
    ///
    /// # Errors
    /// The same range, resource and arithmetic refusals as [`Self::mix_window`].
    pub fn mix_window_with_kernel(
        &self,
        start: u64,
        frames: u64,
        threads: usize,
        kernel: MixKernel,
    ) -> Result<MixReport, SoundError> {
        if threads == 0 {
            return Err(SoundError::ZeroThreads);
        }
        if threads > MAX_MIX_THREADS {
            return Err(SoundError::TooManyThreads {
                requested: threads,
                max: MAX_MIX_THREADS,
            });
        }
        let end = start
            .checked_add(frames)
            .ok_or(SoundError::SampleCountOverflow)?;
        if end > self.config.max_output_frames {
            return Err(SoundError::OutputTooLong {
                frames: end,
                max_frames: self.config.max_output_frames,
            });
        }
        let start = usize::try_from(start).map_err(|_| SoundError::SampleCountOverflow)?;
        let total_frames = usize::try_from(frames).map_err(|_| SoundError::SampleCountOverflow)?;
        let channels = usize::from(self.config.channels);
        let sample_count = total_frames
            .checked_mul(channels)
            .ok_or(SoundError::SampleCountOverflow)?;
        let mut mixed = vec![0.0_f64; sample_count];

        let worker_target = threads.min(total_frames);
        let workers_used = if worker_target == 1 {
            mix_chunk(&mut mixed, start, channels, &self.cues, kernel)?;
            1
        } else if worker_target > 1 {
            let chunk_frames = total_frames.div_ceil(worker_target);
            let chunk_samples = chunk_frames
                .checked_mul(channels)
                .ok_or(SoundError::SampleCountOverflow)?;
            let actual_workers = total_frames.div_ceil(chunk_frames);
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(actual_workers);
                for (chunk_index, chunk) in mixed.chunks_mut(chunk_samples).enumerate() {
                    let start_frame = start + chunk_index * chunk_frames;
                    let cues = &self.cues;
                    handles.push(
                        scope.spawn(move || mix_chunk(chunk, start_frame, channels, cues, kernel)),
                    );
                }
                for handle in handles {
                    match handle.join() {
                        Ok(result) => result?,
                        Err(_) => return Err(SoundError::WorkerPanicked),
                    }
                }
                Ok(())
            })?;
            actual_workers
        } else {
            0
        };

        let mut clipped_samples = 0_u64;
        let mut samples = Vec::with_capacity(mixed.len());
        for (index, sample) in mixed.into_iter().enumerate() {
            if sample.is_nan() {
                return Err(SoundError::IndeterminateMixSample { index });
            }
            if !(-1.0..=1.0).contains(&sample) {
                clipped_samples += 1;
            }
            samples.push(sample.clamp(-1.0, 1.0) as f32);
        }
        Ok(MixReport {
            audio: WavAudio {
                channels: self.config.channels,
                channel_mask: self.config.channel_mask,
                sample_rate: self.config.sample_rate,
                format: SampleFormat::F32,
                samples,
            },
            clipped_samples,
            cues_mixed: self.cues.len(),
            workers_used,
            kernel,
        })
    }
}

fn cue_placement(
    config: MixerConfig,
    input_frames: usize,
    input_rate: u32,
    frame: i64,
    fps: u32,
    time_offset: f64,
) -> Result<(i64, usize), SoundError> {
    if input_rate == 0 {
        return Err(SoundError::InvalidConfig(
            "source sample_rate must be nonzero",
        ));
    }
    let frame_start = frames_to_samples(frame, fps, config.sample_rate)?;
    let offset = seconds_to_samples(time_offset, config.sample_rate)?;
    let start = frame_start
        .checked_add(offset)
        .ok_or(SoundError::PlacementOutOfRange)?;
    let frames = resampled_frame_count(input_frames, input_rate, config.sample_rate)?;
    let frame_count = u64::try_from(frames).map_err(|_| SoundError::SampleCountOverflow)?;
    let end =
        i128::from(start) + i128::try_from(frames).map_err(|_| SoundError::SampleCountOverflow)?;
    if frame_count > config.max_output_frames {
        return Err(SoundError::OutputTooLong {
            frames: frame_count,
            max_frames: config.max_output_frames,
        });
    }
    if frames > 0 && end > i128::from(config.max_output_frames) {
        let required = u64::try_from(end).map_err(|_| SoundError::SampleCountOverflow)?;
        return Err(SoundError::OutputTooLong {
            frames: required,
            max_frames: config.max_output_frames,
        });
    }
    Ok((start, frames))
}

pub(crate) fn validate_audio(audio: &WavAudio) -> Result<(), SoundError> {
    if audio.sample_rate == 0 {
        return Err(SoundError::InvalidConfig(
            "source sample_rate must be nonzero",
        ));
    }
    audio
        .channel_layout()
        .map_err(|_| SoundError::UnsupportedChannelLayout {
            channels: audio.channels,
            channel_mask: audio.channel_mask,
        })?;
    let channels = usize::from(audio.channels);
    if !audio.samples.len().is_multiple_of(channels) {
        return Err(SoundError::MisalignedSamples {
            channels: audio.channels,
            samples: audio.samples.len(),
        });
    }
    if let Some(index) = audio.samples.iter().position(|sample| !sample.is_finite()) {
        return Err(SoundError::NonFiniteSample { index });
    }
    Ok(())
}

fn db_amplitude(value: Option<f64>, parameter: &'static str) -> Result<f64, SoundError> {
    Ok(db_amplitude_optional(value, parameter)?.unwrap_or(1.0))
}

fn db_amplitude_optional(
    value: Option<f64>,
    parameter: &'static str,
) -> Result<Option<f64>, SoundError> {
    let Some(db) = value else {
        return Ok(None);
    };
    if !db.is_finite() {
        return Err(SoundError::InvalidGain { parameter });
    }
    let amplitude = fmn_dmath::pow(10.0, db / DB_DIVISOR);
    if !amplitude.is_finite() {
        return Err(SoundError::InvalidGain { parameter });
    }
    Ok(Some(amplitude))
}

fn map_channels(audio: &WavAudio, output_layout: ChannelLayout) -> Result<Vec<f64>, SoundError> {
    let layout = audio
        .channel_layout()
        .map_err(|_| SoundError::UnsupportedChannelLayout {
            channels: audio.channels,
            channel_mask: audio.channel_mask,
        })?;
    let input_channels = usize::from(audio.channels);
    let output_channels = usize::from(output_layout.channels());
    let frames = audio.samples.len() / input_channels;
    let capacity = frames
        .checked_mul(output_channels)
        .ok_or(SoundError::SampleCountOverflow)?;
    let mut mapped = Vec::with_capacity(capacity);
    if layout == output_layout {
        mapped.extend(audio.samples.iter().map(|&sample| f64::from(sample)));
        return Ok(mapped);
    }
    match (input_channels, output_channels) {
        (1, 2) => {
            for &sample in &audio.samples {
                let sample = f64::from(sample);
                mapped.extend_from_slice(&[sample, sample]);
            }
        }
        (2, 1) => {
            for frame in audio.samples.as_chunks::<2>().0 {
                mapped.push((f64::from(frame[0]) + f64::from(frame[1])) * 0.5);
            }
        }
        (3..=8, 1 | 2) => {
            // WAVE_FORMAT_EXTENSIBLE interleaves in ascending set-bit order.
            // This ordered f64 sum is performed once before resampling and
            // timeline partitioning. LFE is excluded, never folded into bass
            // without an explicit low-pass/bass-management contract.
            let k = std::f64::consts::FRAC_1_SQRT_2;
            let weights: Vec<_> = [
                (0x0001, [1.0, 0.0]), // front left
                (0x0002, [0.0, 1.0]), // front right
                (0x0004, [k, k]),     // front center
                (0x0008, [0.0, 0.0]), // LFE
                (0x0010, [k, 0.0]),   // back left
                (0x0020, [0.0, k]),   // back right
                (0x0100, [0.5, 0.5]), // back center
                (0x0200, [k, 0.0]),   // side left
                (0x0400, [0.0, k]),   // side right
            ]
            .into_iter()
            .filter(|(speaker, _)| layout.mask() & *speaker != 0)
            .map(|(_, weights)| weights)
            .collect();
            for frame in audio.samples.chunks_exact(input_channels) {
                let mut stereo = [0.0_f64; 2];
                for (&sample, weight) in frame.iter().zip(&weights) {
                    let sample = f64::from(sample);
                    stereo[0] += sample * weight[0];
                    stereo[1] += sample * weight[1];
                }
                if output_channels == 1 {
                    mapped.push((stereo[0] + stereo[1]) * 0.5);
                } else {
                    mapped.extend_from_slice(&stereo);
                }
            }
        }
        _ => {
            let target_mask = output_layout.mask();
            let targets: Vec<_> = SPEAKERS
                .into_iter()
                .filter(|speaker| target_mask & speaker != 0)
                .collect();
            let mut weights = [[0.0_f64; MAX_CHANNELS]; MAX_CHANNELS];
            for (source_index, source_speaker) in SPEAKERS
                .into_iter()
                .filter(|speaker| layout.mask() & speaker != 0)
                .enumerate()
            {
                let routes = if layout == ChannelLayout::Mono && target_mask & FRONT_CENTER == 0 {
                    [(FRONT_LEFT, 1.0), (FRONT_RIGHT, 1.0)]
                } else {
                    surround_routes(source_speaker, target_mask)
                };
                for (target_index, &target_speaker) in targets.iter().enumerate() {
                    for (speaker, weight) in routes {
                        if speaker == target_speaker {
                            weights[source_index][target_index] = weight;
                        }
                    }
                }
            }
            // Source-speaker order fixes each reduction before resampling.
            // Neither channel routing nor a narrower target normalizes gain.
            for frame in audio.samples.chunks_exact(input_channels) {
                let mut output = [0.0_f64; MAX_CHANNELS];
                for (source_index, &sample) in frame.iter().enumerate() {
                    for (target_index, mixed) in output[..output_channels].iter_mut().enumerate() {
                        *mixed += f64::from(sample) * weights[source_index][target_index];
                    }
                }
                mapped.extend_from_slice(&output[..output_channels]);
            }
        }
    }
    Ok(mapped)
}

fn surround_routes(source: u32, target_mask: u32) -> [(u32, f64); 2] {
    let single = |speaker, weight| [(speaker, weight), (0, 0.0)];
    if target_mask & source != 0 {
        return single(source, 1.0);
    }
    let k = std::f64::consts::FRAC_1_SQRT_2;
    match source {
        FRONT_CENTER => [(FRONT_LEFT, k), (FRONT_RIGHT, k)],
        BACK_LEFT | BACK_RIGHT => {
            let (side, front) = if source == BACK_LEFT {
                (SIDE_LEFT, FRONT_LEFT)
            } else {
                (SIDE_RIGHT, FRONT_RIGHT)
            };
            if target_mask & BACK_CENTER != 0 {
                single(BACK_CENTER, k)
            } else if target_mask & side != 0 {
                single(side, 1.0)
            } else {
                single(front, k)
            }
        }
        SIDE_LEFT | SIDE_RIGHT => {
            let (back, front) = if source == SIDE_LEFT {
                (BACK_LEFT, FRONT_LEFT)
            } else {
                (BACK_RIGHT, FRONT_RIGHT)
            };
            if target_mask & back != 0 {
                single(back, 1.0)
            } else if target_mask & BACK_CENTER != 0 {
                single(BACK_CENTER, k)
            } else {
                single(front, k)
            }
        }
        BACK_CENTER => {
            if target_mask & BACK_LEFT != 0 {
                [(BACK_LEFT, k), (BACK_RIGHT, k)]
            } else if target_mask & SIDE_LEFT != 0 {
                [(SIDE_LEFT, k), (SIDE_RIGHT, k)]
            } else {
                [(FRONT_LEFT, 0.5), (FRONT_RIGHT, 0.5)]
            }
        }
        // Supported targets always have both fronts. An absent LFE stays
        // absent rather than injecting unfiltered bass into another speaker.
        _ => single(0, 0.0),
    }
}

fn resample(
    input: &[f64],
    channels: u16,
    input_rate: u32,
    output_rate: u32,
) -> Result<Vec<f64>, SoundError> {
    if input_rate == output_rate || input.is_empty() {
        return Ok(input.to_vec());
    }
    let channels = usize::from(channels);
    let input_frames = input.len() / channels;
    let output_frames = resampled_frame_count(input_frames, input_rate, output_rate)?;
    let output_samples = output_frames
        .checked_mul(channels)
        .ok_or(SoundError::SampleCountOverflow)?;
    let input_frames_i64 =
        i64::try_from(input_frames).map_err(|_| SoundError::SampleCountOverflow)?;
    let cutoff = (f64::from(output_rate) / f64::from(input_rate)).min(1.0);
    let phases = resampler_phases(input_rate, output_rate, input_frames, output_frames, cutoff);
    let mut output = vec![0.0_f64; output_samples];
    for output_frame in 0..output_frames {
        let source_numerator = (output_frame as u128) * u128::from(input_rate);
        let base = source_numerator / u128::from(output_rate);
        let remainder = source_numerator % u128::from(output_rate);
        let base = i64::try_from(base).map_err(|_| SoundError::SampleCountOverflow)?;
        let fraction = remainder as f64 / f64::from(output_rate);
        let weights = phases
            .as_ref()
            .map(|phases| &phases[output_frame % phases.len()]);
        let mut sums = [0.0_f64; MAX_CHANNELS];
        let mut weight_sum = 0.0_f64;
        for (tap, delta) in ((-RESAMPLER_RADIUS + 1)..=RESAMPLER_RADIUS).enumerate() {
            let source_frame = base + delta;
            if !(0..input_frames_i64).contains(&source_frame) {
                continue;
            }
            let weight =
                weights.map_or_else(|| resampler_weight(delta, fraction, cutoff), |row| row[tap]);
            let source_frame =
                usize::try_from(source_frame).map_err(|_| SoundError::SampleCountOverflow)?;
            let source_at = source_frame * channels;
            for channel in 0..channels {
                sums[channel] += input[source_at + channel] * weight;
            }
            weight_sum += weight;
        }
        let output_at = output_frame * channels;
        for channel in 0..channels {
            output[output_at + channel] = sums[channel] / weight_sum;
        }
    }
    Ok(output)
}

fn resampler_weight(delta: i64, fraction: f64, cutoff: f64) -> f64 {
    let distance = delta as f64 - fraction;
    let window_phase = std::f64::consts::PI * distance / RESAMPLER_RADIUS as f64;
    let window =
        0.42 + 0.5 * fmn_dmath::cos(window_phase) + 0.08 * fmn_dmath::cos(2.0 * window_phase);
    let sinc_x = cutoff * distance;
    let sinc = if sinc_x == 0.0 {
        1.0
    } else {
        let phase = std::f64::consts::PI * sinc_x;
        fmn_dmath::sin(phase) / phase
    };
    cutoff * sinc * window
}

fn resampler_phases(
    input_rate: u32,
    output_rate: u32,
    input_frames: usize,
    output_frames: usize,
    cutoff: f64,
) -> Option<Vec<[f64; RESAMPLER_TAPS]>> {
    let (mut a, mut b) = (input_rate, output_rate);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let count = usize::try_from(output_rate / a).ok()?;
    if count > MAX_RESAMPLER_PHASES || count >= output_frames {
        return None;
    }
    // The direct loop skips out-of-range taps. A short clip can therefore
    // cost less than a full phase table even when phases repeat. Every output
    // frame has at least min(input_frames, radius) valid taps; only cache when
    // table construction costs less than this conservative direct-work bound.
    let table_weights = (count as u128) * RESAMPLER_TAPS as u128;
    let direct_weights =
        (output_frames as u128) * input_frames.min(RESAMPLER_RADIUS as usize) as u128;
    if table_weights >= direct_weights {
        return None;
    }
    // Store rows in output-index order. After `output_rate / gcd` frames,
    // the integer remainder repeats exactly. Use the ORIGINAL rate in the
    // division: reducing the floating ratio or advancing an accumulated phase
    // would introduce a different rounding history. Boundaries still sum only
    // in-range taps, in their original order, including normalization weights.
    Some(
        (0..count)
            .map(|frame| {
                let numerator = (frame as u128) * u128::from(input_rate);
                let remainder = numerator % u128::from(output_rate);
                let fraction = remainder as f64 / f64::from(output_rate);
                std::array::from_fn(|tap| {
                    resampler_weight(tap as i64 - RESAMPLER_RADIUS + 1, fraction, cutoff)
                })
            })
            .collect(),
    )
}

fn resampled_frame_count(
    input_frames: usize,
    input_rate: u32,
    output_rate: u32,
) -> Result<usize, SoundError> {
    let numerator = (input_frames as u128) * u128::from(output_rate);
    let output_frames = numerator.div_ceil(u128::from(input_rate));
    usize::try_from(output_frames).map_err(|_| SoundError::SampleCountOverflow)
}

fn mix_chunk(
    output: &mut [f64],
    start_frame: usize,
    channels: usize,
    cues: &[PreparedCue],
    kernel: MixKernel,
) -> Result<(), SoundError> {
    match kernel {
        MixKernel::Scalar => {
            mix_chunk_scalar(output, start_frame, channels, cues);
            Ok(())
        }
        MixKernel::Compiled if output.len() < MIX_OVERLAP_BREAK_EVEN_SAMPLES => {
            mix_chunk_scalar(output, start_frame, channels, cues);
            Ok(())
        }
        MixKernel::Compiled => mix_chunk_compiled(output, start_frame, channels, cues),
    }
}

fn mix_chunk_scalar(output: &mut [f64], start_frame: usize, channels: usize, cues: &[PreparedCue]) {
    for (relative_frame, frame) in output.chunks_exact_mut(channels).enumerate() {
        let global_frame = start_frame + relative_frame;
        for (channel, destination) in frame.iter_mut().enumerate() {
            let mut sample = 0.0_f64;
            for cue in cues {
                let local = global_frame as i128 - i128::from(cue.start);
                if local < 0 || local >= cue.frames as i128 {
                    continue;
                }
                if let Some(background_gain) = cue.background_gain {
                    sample *= background_gain;
                }
                let local = local as usize;
                sample += cue.samples[local * channels + channel] * cue.gain;
            }
            *destination = sample;
        }
    }
}

fn mix_chunk_compiled(
    output: &mut [f64],
    start_frame: usize,
    channels: usize,
    cues: &[PreparedCue],
) -> Result<(), SoundError> {
    for cue in cues {
        let Some(overlap) = cue_overlap(output, start_frame, channels, cue)? else {
            continue;
        };
        mix_overlap_compiled(
            overlap.destination,
            overlap.source,
            cue.gain,
            cue.background_gain,
        );
    }
    Ok(())
}

fn cue_overlap<'output, 'cue>(
    output: &'output mut [f64],
    start_frame: usize,
    channels: usize,
    cue: &'cue PreparedCue,
) -> Result<Option<OverlapSlices<'output, 'cue>>, SoundError> {
    let chunk_frames = output.len() / channels;
    let chunk_start = i128::try_from(start_frame).map_err(|_| SoundError::SampleCountOverflow)?;
    let chunk_end = chunk_start
        .checked_add(i128::try_from(chunk_frames).map_err(|_| SoundError::SampleCountOverflow)?)
        .ok_or(SoundError::SampleCountOverflow)?;
    let cue_start = i128::from(cue.start);
    let cue_end = cue_start
        .checked_add(i128::try_from(cue.frames).map_err(|_| SoundError::SampleCountOverflow)?)
        .ok_or(SoundError::SampleCountOverflow)?;
    let overlap_start = chunk_start.max(cue_start);
    let overlap_end = chunk_end.min(cue_end);
    if overlap_start >= overlap_end {
        return Ok(None);
    }

    let destination_frame = usize::try_from(overlap_start - chunk_start)
        .map_err(|_| SoundError::SampleCountOverflow)?;
    let source_frame =
        usize::try_from(overlap_start - cue_start).map_err(|_| SoundError::SampleCountOverflow)?;
    let frames = usize::try_from(overlap_end - overlap_start)
        .map_err(|_| SoundError::SampleCountOverflow)?;
    let destination_start = destination_frame
        .checked_mul(channels)
        .ok_or(SoundError::SampleCountOverflow)?;
    let source_start = source_frame
        .checked_mul(channels)
        .ok_or(SoundError::SampleCountOverflow)?;
    let samples = frames
        .checked_mul(channels)
        .ok_or(SoundError::SampleCountOverflow)?;
    let destination_end = destination_start
        .checked_add(samples)
        .ok_or(SoundError::SampleCountOverflow)?;
    let source_end = source_start
        .checked_add(samples)
        .ok_or(SoundError::SampleCountOverflow)?;
    let destination = output
        .get_mut(destination_start..destination_end)
        .ok_or(SoundError::SampleCountOverflow)?;
    let source = cue
        .samples
        .get(source_start..source_end)
        .ok_or(SoundError::SampleCountOverflow)?;
    Ok(Some(OverlapSlices {
        destination,
        source,
    }))
}

fn mix_overlap_compiled(
    destination: &mut [f64],
    source: &[f64],
    gain: f64,
    background_gain: Option<f64>,
) {
    #[cfg(not(any(
        all(
            target_arch = "x86_64",
            target_feature = "avx2",
            target_feature = "bmi2",
            target_feature = "fma",
            not(target_feature = "avx512f")
        ),
        all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "avx512bw",
            target_feature = "avx512dq",
            target_feature = "avx512vl"
        ),
        all(target_arch = "aarch64", target_feature = "neon")
    )))]
    mix_overlap_scalar(destination, source, gain, background_gain);

    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx2",
        target_feature = "bmi2",
        target_feature = "fma",
        not(target_feature = "avx512f")
    ))]
    mix_overlap_simd::<4>(destination, source, gain, background_gain);

    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "avx512dq",
        target_feature = "avx512vl"
    ))]
    mix_overlap_simd::<8>(destination, source, gain, background_gain);

    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    mix_overlap_simd::<2>(destination, source, gain, background_gain);
}

fn mix_overlap_scalar(
    destination: &mut [f64],
    source: &[f64],
    gain: f64,
    background_gain: Option<f64>,
) {
    for (destination, &source) in destination.iter_mut().zip(source) {
        if let Some(background_gain) = background_gain {
            *destination *= background_gain;
        }
        *destination += source * gain;
    }
}

#[cfg(any(
    test,
    all(
        target_arch = "x86_64",
        target_feature = "avx2",
        target_feature = "bmi2",
        target_feature = "fma"
    ),
    all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "avx512dq",
        target_feature = "avx512vl"
    ),
    all(target_arch = "aarch64", target_feature = "neon")
))]
fn mix_overlap_simd<const LANES: usize>(
    destination: &mut [f64],
    source: &[f64],
    gain: f64,
    background_gain: Option<f64>,
) {
    use std::simd::Simd;

    let complete = destination.len().min(source.len()) / LANES * LANES;
    let gain_vector = Simd::<f64, LANES>::splat(gain);
    let background_vector = background_gain.map(Simd::<f64, LANES>::splat);
    for (destination, source) in destination[..complete]
        .as_chunks_mut::<LANES>()
        .0
        .iter_mut()
        .zip(source[..complete].as_chunks::<LANES>().0)
    {
        let mut mixed = Simd::from_array(*destination);
        if let Some(background_gain) = background_vector {
            mixed *= background_gain;
        }
        mixed += Simd::from_array(*source) * gain_vector;
        *destination = mixed.to_array();
    }
    mix_overlap_scalar(
        &mut destination[complete..],
        &source[complete..],
        gain,
        background_gain,
    );
}

/// Convert one frame-grid position to the output sample grid exactly.
///
/// This is the same rational conversion [`SoundMixer`] applies to cue
/// placement (round-half-up on the exact integer ratio), exposed so a
/// composition root can size its timeline floor without duplicating the
/// placement rule.
///
/// # Errors
/// A zero `fps` or `sample_rate`, or a ratio outside the signed `i64`
/// sample timeline ([`SoundError::PlacementOutOfRange`]).
pub fn frames_to_samples(frames: i64, fps: u32, sample_rate: u32) -> Result<i64, SoundError> {
    if fps == 0 {
        return Err(SoundError::InvalidConfig("cue fps must be nonzero"));
    }
    if sample_rate == 0 {
        return Err(SoundError::InvalidConfig("sample_rate must be nonzero"));
    }
    round_ratio(
        i128::from(frames) * i128::from(sample_rate),
        u128::from(fps),
    )
}
fn round_ratio(numerator: i128, denominator: u128) -> Result<i64, SoundError> {
    let negative = numerator.is_negative();
    let magnitude = numerator.unsigned_abs();
    let whole = magnitude / denominator;
    let remainder = magnitude % denominator;
    let rounded = whole + u128::from(remainder >= denominator.div_ceil(2));
    signed_i64(rounded, negative)
}

/// Round the exact received f64 timestamp onto a sample grid, with ties away
/// from zero. No intermediate floating-point multiplication is performed.
///
/// # Errors
/// A zero sample rate, non-finite timestamp or unrepresentable signed sample position.
pub fn seconds_to_samples(seconds: f64, sample_rate: u32) -> Result<i64, SoundError> {
    if sample_rate == 0 {
        return Err(SoundError::InvalidConfig("sample_rate must be nonzero"));
    }
    if !seconds.is_finite() {
        return Err(SoundError::PlacementOutOfRange);
    }
    let bits = seconds.to_bits();
    let negative = bits >> 63 != 0;
    let biased = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & 0x000f_ffff_ffff_ffff;
    let (mantissa, exponent) = if biased == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1_u64 << 52), biased - 1075)
    };
    if mantissa == 0 {
        return Ok(0);
    }
    let magnitude = u128::from(mantissa) * u128::from(sample_rate);
    let rounded = if exponent >= 0 {
        let shift = exponent as u32;
        // checked_shl only validates the shift count: discarded high bits can
        // otherwise turn a finite, unrepresentable offset into sample zero.
        if shift >= u128::BITS || magnitude > (u128::MAX >> shift) {
            return Err(SoundError::PlacementOutOfRange);
        }
        magnitude << shift
    } else {
        let shift = exponent.unsigned_abs();
        if shift >= 128 {
            0
        } else {
            let whole = magnitude >> shift;
            let remainder_mask = (1_u128 << shift) - 1;
            let remainder = magnitude & remainder_mask;
            whole + u128::from(remainder >= (1_u128 << (shift - 1)))
        }
    };
    signed_i64(rounded, negative)
}

fn signed_i64(magnitude: u128, negative: bool) -> Result<i64, SoundError> {
    if negative {
        let limit = (i64::MAX as u128) + 1;
        if magnitude > limit {
            return Err(SoundError::PlacementOutOfRange);
        }
        if magnitude == limit {
            Ok(i64::MIN)
        } else {
            let value = i64::try_from(magnitude).map_err(|_| SoundError::PlacementOutOfRange)?;
            Ok(-value)
        }
    } else {
        i64::try_from(magnitude).map_err(|_| SoundError::PlacementOutOfRange)
    }
}

fn splitmix64(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

fn unit_f64(value: u64) -> f64 {
    (value >> 11) as f64 * (1.0 / 9_007_199_254_740_992.0)
}

fn tpdf(seed: u64, counter: u64) -> f64 {
    let first = splitmix64(seed ^ counter.wrapping_mul(0xd2b7_4407_b1ce_6e93));
    let second = splitmix64(seed ^ counter.wrapping_mul(0xca5a_8263_9512_1157) ^ u64::MAX);
    unit_f64(first) - unit_f64(second)
}

#[cfg(test)]
mod tests {
    extern crate test;

    use super::*;
    use std::hint::black_box;
    use test::Bencher;

    fn audio(sample_rate: u32, channels: u16, format: SampleFormat, samples: &[f32]) -> WavAudio {
        WavAudio {
            channels,
            channel_mask: None,
            sample_rate,
            format,
            samples: samples.to_vec(),
        }
    }

    fn config(sample_rate: u32, channels: u16) -> MixerConfig {
        MixerConfig {
            sample_rate,
            channels,
            channel_mask: None,
            max_output_frames: 100_000,
        }
    }

    fn layout_audio(sample_rate: u32, layout: ChannelLayout, samples: &[f32]) -> WavAudio {
        WavAudio {
            channel_mask: Some(layout.mask()),
            ..audio(sample_rate, layout.channels(), SampleFormat::F32, samples)
        }
    }

    fn cue(samples: &[f32], frame: i64, fps: u32) -> SoundCue {
        SoundCue::new(audio(8, 1, SampleFormat::F32, samples), frame, fps)
    }

    #[test]
    fn compiled_kernel_names_the_governed_artifact_tier_and_lane_count() {
        assert_eq!(MixKernel::ALL, &[MixKernel::Scalar, MixKernel::Compiled]);
        assert_eq!(MixKernel::Scalar.name(), "scalar");
        assert_eq!(MixKernel::Scalar.lanes(), 1);
        assert_eq!(MixKernel::Compiled.name(), COMPILED_MIX_TIER.name());
        assert_eq!(MixKernel::Compiled.lanes(), COMPILED_MIX_LANES);
    }

    #[test]
    fn every_explicit_layout_keeps_labeled_speakers_through_native_wav_output() {
        for layout in [
            ChannelLayout::Mono,
            ChannelLayout::Stereo,
            ChannelLayout::StereoWithLfe,
            ChannelLayout::Surround3,
            ChannelLayout::Quad,
            ChannelLayout::Surround4,
            ChannelLayout::Surround5,
            ChannelLayout::Surround5Side,
            ChannelLayout::Surround5Point1,
            ChannelLayout::Surround5Point1Side,
            ChannelLayout::Surround6Point1,
            ChannelLayout::Surround7Point1,
        ] {
            let channels = usize::from(layout.channels());
            // One distinct, exactly s16-representable impulse per speaker.
            let mut samples = vec![0.0; channels * channels];
            for speaker in 0..channels {
                samples[speaker * channels + speaker] = 0.25 + speaker as f32 / 32.0;
            }
            let selected = config(48_000, 2).with_channel_layout(layout);
            assert_eq!(selected.channel_layout().unwrap(), layout);
            let mut mixer = SoundMixer::new(selected).unwrap();
            mixer
                .add(SoundCue::new(layout_audio(48_000, layout, &samples), 0, 30))
                .unwrap();
            let report = mixer.mix(4).unwrap();
            assert_eq!(report.audio.samples, samples, "{layout:?}");
            assert_eq!(report.audio.channel_mask, Some(layout.mask()));
            assert_eq!(report.clipped_samples, 0);
            for format in [SampleFormat::S16, SampleFormat::F32] {
                let wav = report.wav_bytes(format, DitherPolicy::None).unwrap();
                assert_eq!(&wav[20..22], &0xfffe_u16.to_le_bytes());
                let decoded =
                    fmn_codec::decode_wav(&wav, &fmn_codec::WavLimits::default()).unwrap();
                assert_eq!(decoded.channel_mask, Some(layout.mask()));
                assert_eq!(decoded.channel_layout().unwrap(), layout);
                assert_eq!(decoded.samples, samples, "{layout:?}, {format:?}");
            }
        }
    }

    #[test]
    fn legacy_outputs_keep_their_original_wav_headers_and_samples() {
        for channels in [1, 2] {
            let mut mixer = SoundMixer::new(config(48_000, channels)).unwrap();
            mixer
                .add(SoundCue::new(
                    audio(48_000, 2, SampleFormat::F32, &[0.25, -0.5, 0.75, 0.125]),
                    0,
                    30,
                ))
                .unwrap();
            let report = mixer.mix(1).unwrap();
            assert_eq!(report.audio.channel_mask, None);
            for format in [SampleFormat::S16, SampleFormat::F32] {
                assert_eq!(
                    report.wav_bytes(format, DitherPolicy::None).unwrap(),
                    fmn_codec::encode_wav(channels, 48_000, format, &report.audio.samples)
                );
            }
        }
        for (channels, mask) in [(2, 0x003f), (6, 0), (6, 0x0003), (8, 0x8000_003f)] {
            assert!(matches!(
                SoundMixer::new(MixerConfig {
                    channel_mask: Some(mask),
                    ..config(48_000, channels)
                }),
                Err(SoundError::UnsupportedChannelLayout { .. })
            ));
        }
    }

    #[test]
    fn unspecified_mono_stereo_masks_and_wav_rate_overflow_follow_codec_policy() {
        for channels in [1, 2] {
            let mixer = SoundMixer::new(MixerConfig {
                channel_mask: Some(0),
                ..config(48_000, channels)
            })
            .unwrap();
            // An empty mix still retains the requested extensible envelope.
            // WAVE's zero mask means unspecified speakers and decodes as None.
            let report = mixer.mix(1).unwrap();
            assert_eq!(report.audio.channel_mask, Some(0));
            let wav = report
                .wav_bytes(SampleFormat::S16, DitherPolicy::None)
                .unwrap();
            assert_eq!(wav.len(), 68);
            let decoded = fmn_codec::decode_wav(&wav, &fmn_codec::WavLimits::default()).unwrap();
            assert_eq!(decoded.channels, channels);
            assert_eq!(decoded.channel_mask, None);
        }
        for selected in [
            config(u32::MAX, 2),
            config(u32::MAX, 2).with_channel_layout(ChannelLayout::Surround7Point1),
        ] {
            let report = SoundMixer::new(selected).unwrap().mix(1).unwrap();
            for (format, dither) in [
                (SampleFormat::F32, DitherPolicy::None),
                (SampleFormat::S16, DitherPolicy::Tpdf { seed: 17 }),
            ] {
                assert_eq!(
                    report.wav_bytes(format, dither),
                    Err(SoundError::Wav(WavError::BadFmt("byte rate overflow")))
                );
            }
        }
    }

    fn assert_speaker_routes(source: ChannelLayout, target: ChannelLayout, expected: &[&[f64]]) {
        let channels = usize::from(source.channels());
        let mut impulses = vec![0.0; channels * channels];
        for speaker in 0..channels {
            impulses[speaker * channels + speaker] = 1.0;
        }
        let actual = map_channels(&layout_audio(48_000, source, &impulses), target).unwrap();
        let expected: Vec<_> = expected
            .iter()
            .flat_map(|row| row.iter().copied())
            .collect();
        assert_eq!(actual, expected, "{source:?} -> {target:?}");
    }

    #[test]
    fn surround_remapping_preserves_lfe_and_distinguishes_back_from_side() {
        use ChannelLayout::{
            Surround5Point1, Surround5Point1Side, Surround6Point1, Surround7Point1,
        };
        let k = std::f64::consts::FRAC_1_SQRT_2;
        assert_speaker_routes(
            Surround7Point1,
            Surround6Point1,
            &[
                &[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], // FL -> FL
                &[0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0], // FR -> FR
                &[0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0], // FC -> FC
                &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0], // LFE -> LFE
                &[0.0, 0.0, 0.0, 0.0, k, 0.0, 0.0],   // BL -> BC
                &[0.0, 0.0, 0.0, 0.0, k, 0.0, 0.0],   // BR -> BC
                &[0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0], // SL -> SL
                &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0], // SR -> SR
            ],
        );
        assert_speaker_routes(
            Surround6Point1,
            Surround7Point1,
            &[
                &[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                &[0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                &[0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0],
                &[0.0, 0.0, 0.0, 0.0, k, k, 0.0, 0.0], // BC -> BL/BR
                &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0],
            ],
        );
        for (source, target) in [
            (Surround5Point1, Surround5Point1Side),
            (Surround5Point1Side, Surround5Point1),
        ] {
            // The back/side substitution preserves each corresponding channel,
            // including the LFE at index three, without extra attenuation.
            let samples = [0.125, 0.25, 0.375, 0.5, 0.625, 0.75];
            assert_eq!(
                map_channels(&layout_audio(48_000, source, &samples), target).unwrap(),
                samples.map(f64::from)
            );
        }
        assert_speaker_routes(
            Surround7Point1,
            Surround5Point1Side,
            &[
                &[1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                &[0.0, 1.0, 0.0, 0.0, 0.0, 0.0],
                &[0.0, 0.0, 1.0, 0.0, 0.0, 0.0],
                &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                &[0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                &[0.0, 0.0, 0.0, 0.0, 0.0, 1.0],
                &[0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                &[0.0, 0.0, 0.0, 0.0, 0.0, 1.0],
            ],
        );
    }

    #[test]
    fn mono_stereo_and_missing_speakers_have_explicit_surround_routes() {
        let k = std::f64::consts::FRAC_1_SQRT_2;
        assert_speaker_routes(
            ChannelLayout::Mono,
            ChannelLayout::Surround5Point1,
            &[&[0.0, 0.0, 1.0, 0.0, 0.0, 0.0]],
        );
        assert_speaker_routes(
            ChannelLayout::Mono,
            ChannelLayout::Quad,
            &[&[1.0, 1.0, 0.0, 0.0]],
        );
        assert_speaker_routes(
            ChannelLayout::Stereo,
            ChannelLayout::Surround5Point1,
            &[
                &[1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                &[0.0, 1.0, 0.0, 0.0, 0.0, 0.0],
            ],
        );
        assert_speaker_routes(
            ChannelLayout::Surround7Point1,
            ChannelLayout::Surround3,
            &[
                &[1.0, 0.0, 0.0],
                &[0.0, 1.0, 0.0],
                &[0.0, 0.0, 1.0],
                &[0.0, 0.0, 0.0], // target has no LFE
                &[k, 0.0, 0.0],
                &[0.0, k, 0.0],
                &[k, 0.0, 0.0],
                &[0.0, k, 0.0],
            ],
        );
        assert_speaker_routes(
            ChannelLayout::Surround4,
            ChannelLayout::StereoWithLfe,
            &[
                &[1.0, 0.0, 0.0],
                &[0.0, 1.0, 0.0],
                &[k, k, 0.0],
                &[0.5, 0.5, 0.0], // back center; no synthesized LFE
            ],
        );
        assert_speaker_routes(
            ChannelLayout::Surround4,
            ChannelLayout::Surround5Side,
            &[
                &[1.0, 0.0, 0.0, 0.0, 0.0],
                &[0.0, 1.0, 0.0, 0.0, 0.0],
                &[0.0, 0.0, 1.0, 0.0, 0.0],
                &[0.0, 0.0, 0.0, k, k],
            ],
        );
    }

    #[test]
    fn surround_resampling_matches_independent_mono_oracles_without_crosstalk() {
        for (input_rate, output_rate) in [(44_100, 48_000), (48_000, 16_000)] {
            let input: Vec<f64> = (0..521 * 8)
                .map(|index| ((index * 73 % 257) as f64 - 128.0) / 512.0)
                .collect();
            let actual = resample(&input, 8, input_rate, output_rate).unwrap();
            for channel in 0..8 {
                let mono: Vec<_> = input.chunks_exact(8).map(|frame| frame[channel]).collect();
                let expected = resample_direct_oracle(&mono, 1, input_rate, output_rate);
                assert_eq!(actual.len(), expected.len() * 8);
                for (frame, &sample) in expected.iter().enumerate() {
                    assert_eq!(actual[frame * 8 + channel].to_bits(), sample.to_bits());
                }
            }
        }
    }

    #[test]
    fn surround_wav_dither_and_overlaps_are_identical_across_kernels_and_threads() {
        let layout = ChannelLayout::Surround7Point1;
        let samples: Vec<_> = (0..521 * 8)
            .map(|index| ((index * 73 % 257) as f32 - 128.0) / 512.0)
            .collect();
        let mut mixer = SoundMixer::new(config(48_000, 2).with_channel_layout(layout)).unwrap();
        for index in -1..=2 {
            let mut cue = SoundCue::new(layout_audio(44_100, layout, &samples), index, 480);
            cue.gain = Some(3.0);
            cue.gain_to_background = Some(-1.5);
            mixer.add(cue).unwrap();
        }
        let reference = mixer.mix_with_kernel(1, MixKernel::Scalar).unwrap();
        for &kernel in MixKernel::ALL {
            for threads in [1, 4, 16] {
                let actual = mixer.mix_with_kernel(threads, kernel).unwrap();
                assert_eq!(actual.audio, reference.audio);
                assert_eq!(actual.clipped_samples, reference.clipped_samples);
                for (format, dither) in [
                    (SampleFormat::F32, DitherPolicy::None),
                    (SampleFormat::S16, DitherPolicy::Tpdf { seed: 17 }),
                ] {
                    assert_eq!(
                        actual.wav_bytes(format, dither).unwrap(),
                        reference.wav_bytes(format, dither).unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn timeline_floor_extends_the_mix_with_digital_silence() {
        let mut mixer = SoundMixer::new(config(8, 1))
            .expect("mixer")
            .with_timeline_frames(10);
        mixer.add(cue(&[0.5, 0.5], 0, 8)).expect("cue");
        let report = mixer.mix(1).expect("floor-extended mix");
        assert_eq!(report.audio.samples.len(), 10);
        assert_eq!(report.audio.samples[..2], [0.5, 0.5]);
        assert!(report.audio.samples[2..].iter().all(|&s| s == 0.0));

        // A cue longer than the floor still extends the timeline, and a
        // floor beyond the allocation budget is a named refusal.
        let mut longer = SoundMixer::new(config(8, 1))
            .expect("mixer")
            .with_timeline_frames(3);
        longer.add(cue(&[0.5; 5], 0, 8)).expect("cue");
        assert_eq!(longer.mix(1).expect("mix").audio.samples.len(), 5);
        let too_long = SoundMixer::new(MixerConfig {
            max_output_frames: 4,
            ..config(8, 1)
        })
        .expect("mixer")
        .with_timeline_frames(5);
        assert!(matches!(
            too_long.mix(1),
            Err(SoundError::OutputTooLong {
                frames: 5,
                max_frames: 4
            })
        ));

        // No floor: the cue-derived length is unchanged.
        let mut plain = SoundMixer::new(config(8, 1)).expect("mixer");
        plain.add(cue(&[0.5, 0.5], 0, 8)).expect("cue");
        assert_eq!(plain.mix(1).expect("mix").audio.samples.len(), 2);
    }

    #[test]
    fn frames_to_samples_matches_the_cue_placement_rule_and_refuses_zero_grids() {
        assert_eq!(
            frames_to_samples(30, 30, 48_000).expect("one second"),
            48_000
        );
        assert_eq!(frames_to_samples(1, 30, 48_000).expect("one frame"), 1_600);
        // Round-half-up on the exact ratio, matching cue placement.
        assert_eq!(frames_to_samples(1, 3, 10).expect("round up"), 3);
        assert_eq!(frames_to_samples(-1, 30, 48_000).expect("negative"), -1_600);
        assert!(matches!(
            frames_to_samples(1, 0, 48_000),
            Err(SoundError::InvalidConfig(_))
        ));
        assert!(matches!(
            frames_to_samples(1, 30, 0),
            Err(SoundError::InvalidConfig(_))
        ));
    }

    #[test]
    fn cue_end_metadata_matches_resampled_and_clipped_mix_lengths() {
        let mut mixer = SoundMixer::new(config(8, 1)).unwrap();
        // Two frames at 3 Hz become ceil(16/3) = six frames. Start at
        // round(1*8/2) + round(-.125*8) = three, so the end is nine.
        assert_eq!(mixer.cue_end_frame(2, 3, 1, 2, -0.125).unwrap(), 9);
        mixer
            .add(SoundCue {
                audio: audio(3, 1, SampleFormat::F32, &[0.25, 0.5]),
                frame: 1,
                fps: 2,
                time_offset: -0.125,
                gain: None,
                gain_to_background: None,
            })
            .unwrap();
        assert_eq!(mixer.mix(1).unwrap().audio.samples.len(), 9);
        assert_eq!(mixer.cue_end_frame(2, 3, -1, 2, 0.0).unwrap(), 2);
        assert_eq!(mixer.cue_end_frame(2, 3, -2, 2, 0.0).unwrap(), 0);
        assert_eq!(mixer.cue_end_frame(0, 3, 999_999, 1, 0.0).unwrap(), 0);
        assert!(mixer.cue_end_frame(1, 0, 0, 1, 0.0).is_err());
        assert!(mixer.cue_end_frame(1, 3, 0, 0, 0.0).is_err());
        assert!(matches!(
            mixer.cue_end_frame(2, 3, 999_999, 1, 0.0),
            Err(SoundError::OutputTooLong { .. })
        ));
    }

    #[test]
    fn golden_offsets_overlaps_negative_clip_and_past_end() {
        let mut mixer = SoundMixer::new(config(8, 1)).expect("mixer");
        mixer
            .add(cue(&[0.25, 0.25, 0.25, 0.25], 0, 4))
            .expect("background");
        mixer
            .add(cue(&[0.5, 0.5, 0.5], 1, 4))
            .expect("past-end overlay");
        let mut negative = cue(&[1.0, 0.75, 0.5, 0.25], 0, 4);
        negative.time_offset = -0.25;
        mixer.add(negative).expect("pre-zero overlay");

        let report = mixer.mix(4).expect("mix");
        assert_eq!(report.audio.samples, [0.75, 0.5, 0.75, 0.75, 0.5]);
        assert_eq!(report.clipped_samples, 0);
        let wav = report
            .wav_bytes(SampleFormat::S16, DitherPolicy::None)
            .expect("certified wav");
        assert_eq!(
            fmn_hash::sha256::sha256(&wav).to_hex(),
            "c8aeb8739332df3a03f4ea350a2ba0d0a0ab0fedd1638191763b227dcd975710"
        );
    }

    #[test]
    fn gain_and_background_duck_are_db_and_insertion_ordered() {
        let half_db = -6.020_599_913_279_624;
        let mut mixer = SoundMixer::new(config(8, 1)).expect("mixer");
        mixer.add(cue(&[0.8, 0.8], 0, 8)).expect("background");
        let mut foreground = cue(&[0.4, 0.4], 0, 8);
        foreground.gain = Some(half_db);
        foreground.gain_to_background = Some(half_db);
        mixer.add(foreground).expect("foreground");
        let report = mixer.mix(1).expect("mix");
        for sample in report.audio.samples {
            assert!((sample - 0.6).abs() < 1.0e-6, "{sample}");
        }

        let mut reversed = SoundMixer::new(config(8, 1)).expect("mixer");
        let mut foreground = cue(&[0.4], 0, 8);
        foreground.gain_to_background = Some(half_db);
        reversed.add(foreground).expect("foreground");
        reversed.add(cue(&[0.8], 0, 8)).expect("background");
        assert_eq!(
            reversed.mix(1).expect("mix").audio.samples,
            [1.0],
            "ducking affects only the already-mixed background"
        );
    }

    #[test]
    fn i16_i24_f32_share_the_defined_channel_matrix() {
        for format in [SampleFormat::S16, SampleFormat::S24, SampleFormat::F32] {
            let mut stereo = SoundMixer::new(config(8, 2)).expect("stereo");
            stereo
                .add(SoundCue::new(audio(8, 1, format, &[0.25, -0.5]), 0, 8))
                .expect("mono source");
            assert_eq!(
                stereo.mix(2).expect("mix").audio.samples,
                [0.25, 0.25, -0.5, -0.5]
            );

            let mut mono = SoundMixer::new(config(8, 1)).expect("mono");
            mono.add(SoundCue::new(
                audio(8, 2, format, &[1.0, -1.0, 0.5, 0.25]),
                0,
                8,
            ))
            .expect("stereo source");
            assert_eq!(mono.mix(2).expect("mix").audio.samples, [0.0, 0.375]);
        }
    }

    fn tone(rate: u32, frequency: u32, frames: usize) -> Vec<f32> {
        (0..frames)
            .map(|index| {
                let phase = 2.0 * std::f64::consts::PI * f64::from(frequency) * index as f64
                    / f64::from(rate);
                (0.5 * fmn_dmath::sin(phase)) as f32
            })
            .collect()
    }

    fn rms(samples: &[f32]) -> f64 {
        let energy = samples
            .iter()
            .map(|&sample| f64::from(sample) * f64::from(sample))
            .sum::<f64>();
        (energy / samples.len() as f64).sqrt()
    }

    fn resampled_tone(frequency: u32) -> Vec<f32> {
        let mut mixer = SoundMixer::new(config(16_000, 1)).expect("mixer");
        mixer
            .add(SoundCue::new(
                audio(
                    48_000,
                    1,
                    SampleFormat::F32,
                    &tone(48_000, frequency, 12_288),
                ),
                0,
                16_000,
            ))
            .expect("resample");
        mixer.mix(4).expect("mix").audio.samples
    }

    // Frozen pre-phase-cache scalar algorithm. Deliberately do not call the
    // production coefficient helper: this oracle locks its expression order,
    // boundary normalization and f64 bits independently of the cached route.
    fn resample_direct_oracle(
        input: &[f64],
        channels: u16,
        input_rate: u32,
        output_rate: u32,
    ) -> Vec<f64> {
        if input_rate == output_rate || input.is_empty() {
            return input.to_vec();
        }
        let channels = usize::from(channels);
        let input_frames = input.len() / channels;
        let output_frames = ((input_frames as u128) * u128::from(output_rate))
            .div_ceil(u128::from(input_rate)) as usize;
        let cutoff = (f64::from(output_rate) / f64::from(input_rate)).min(1.0);
        let mut output = vec![0.0_f64; output_frames * channels];
        for output_frame in 0..output_frames {
            let source_numerator = (output_frame as u128) * u128::from(input_rate);
            let base = (source_numerator / u128::from(output_rate)) as i64;
            let remainder = source_numerator % u128::from(output_rate);
            let fraction = remainder as f64 / f64::from(output_rate);
            let mut sums = [0.0_f64; 2];
            let mut weight_sum = 0.0_f64;
            for delta in -31..=32 {
                let source_frame = base + delta;
                if !(0..input_frames as i64).contains(&source_frame) {
                    continue;
                }
                let distance = delta as f64 - fraction;
                let window_phase = std::f64::consts::PI * distance / 32.0;
                let window = 0.42
                    + 0.5 * fmn_dmath::cos(window_phase)
                    + 0.08 * fmn_dmath::cos(2.0 * window_phase);
                let sinc_x = cutoff * distance;
                let sinc = if sinc_x == 0.0 {
                    1.0
                } else {
                    let phase = std::f64::consts::PI * sinc_x;
                    fmn_dmath::sin(phase) / phase
                };
                let weight = cutoff * sinc * window;
                let source_at = source_frame as usize * channels;
                for channel in 0..channels {
                    sums[channel] += input[source_at + channel] * weight;
                }
                weight_sum += weight;
            }
            let output_at = output_frame * channels;
            for channel in 0..channels {
                output[output_at + channel] = sums[channel] / weight_sum;
            }
        }
        output
    }

    #[test]
    fn exact_resampler_phases_preserve_direct_scalar_bits() {
        for (input_rate, output_rate) in [
            (24_000, 48_000),
            (48_000, 24_000),
            (44_100, 48_000),
            (48_000, 44_100),
            (48_000, 48_000),
            (47_999, 48_000), // Coprime: direct fallback, no unbounded table.
            (u32::MAX - 1, u32::MAX),
        ] {
            for frames in [0, 1, 2, 31, 32, 33, 65, 521] {
                for channels in [1_u16, 2] {
                    let input: Vec<f64> = (0..frames * usize::from(channels))
                        .map(|index| ((index * 73 % 257) as f64 - 128.0) / 512.0)
                        .collect();
                    let expected =
                        resample_direct_oracle(&input, channels, input_rate, output_rate);
                    let actual =
                        resample(&input, channels, input_rate, output_rate).expect("resample");
                    assert_eq!(actual.len(), expected.len());
                    for (index, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
                        assert_eq!(
                            actual.to_bits(),
                            expected.to_bits(),
                            "{input_rate}→{output_rate}, {frames} frames, {channels} channels, sample {index}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn resampler_phase_storage_is_bounded_and_requires_reuse() {
        assert_eq!(
            resampler_phases(24_000, 48_000, 47_000, 94_000, 1.0)
                .expect("two phases")
                .len(),
            2
        );
        assert_eq!(
            resampler_phases(44_100, 48_000, 44_100, 48_000, 1.0)
                .expect("160 phases")
                .len(),
            160
        );
        assert!(
            resampler_phases(24_000, 48_000, 1, 2, 1.0).is_none(),
            "no phase repeats"
        );
        assert!(
            resampler_phases(47_999, 48_000, 95_998, 96_000, 1.0).is_none(),
            "coprime rate budget"
        );
        assert!(
            resampler_phases(
                1,
                MAX_RESAMPLER_PHASES as u32 + 1,
                4,
                4 * (MAX_RESAMPLER_PHASES + 1),
                1.0,
            )
            .is_none()
        );
        assert!(
            resampler_phases(24_000, 48_000, 2, 4, 1.0).is_none(),
            "8 valid direct coefficients cost less than a 128-coefficient table"
        );
        assert!(
            resampler_phases(1, 2_048, 2, 4_096, 1.0).is_none(),
            "extreme short upsampling must not build a 1 MiB table"
        );
    }

    #[test]
    fn short_extreme_upsampling_preserves_direct_scalar_bits() {
        for channels in [1_u16, 2] {
            let input: Vec<f64> = (0..2 * usize::from(channels))
                .map(|index| index as f64 / 8.0 - 0.25)
                .collect();
            let expected = resample_direct_oracle(&input, channels, 1, 2_048);
            let actual = resample(&input, channels, 1, 2_048).expect("short upsample");
            assert_eq!(actual.len(), expected.len());
            for (index, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
                assert_eq!(
                    actual.to_bits(),
                    expected.to_bits(),
                    "short upsample, {channels} channels, sample {index}"
                );
            }
        }
    }

    #[test]
    fn cached_resampling_keeps_channel_mapping_placement_and_wav_bytes() {
        for (input_channels, output_channels) in [(1, 2), (2, 1), (2, 2)] {
            let source: Vec<f32> = (0..521 * usize::from(input_channels))
                .map(|index| ((index * 73 % 257) as f32 - 128.0) / 512.0)
                .collect();
            let audio = audio(24_000, input_channels, SampleFormat::F32, &source);
            let mapped = map_channels(
                &audio,
                ChannelLayout::from_mask(output_channels, None).expect("mono/stereo"),
            )
            .expect("map channels");
            let expected = resample_direct_oracle(&mapped, output_channels, 24_000, 48_000);
            let mut reference = SoundMixer::new(config(48_000, output_channels))
                .expect("reference")
                .with_timeline_frames(1_100);
            reference.cues.push(PreparedCue {
                start: -4,
                frames: 1_042,
                samples: expected,
                gain: 1.0,
                background_gain: None,
            });
            let mut actual = SoundMixer::new(config(48_000, output_channels))
                .expect("mixer")
                .with_timeline_frames(1_100);
            let mut cue = SoundCue::new(audio, -3, 48_000);
            cue.time_offset = -1.0 / 48_000.0;
            actual.add(cue).expect("resampled cue");
            let expected = reference
                .mix(1)
                .expect("reference mix")
                .wav_bytes(SampleFormat::F32, DitherPolicy::None)
                .expect("reference WAV");
            for threads in [1, 4, 16] {
                let wav = actual
                    .mix(threads)
                    .expect("mix")
                    .wav_bytes(SampleFormat::F32, DitherPolicy::None)
                    .expect("WAV");
                assert_eq!(
                    wav, expected,
                    "{input_channels}→{output_channels} channels, {threads} threads"
                );
            }
        }
    }

    #[test]
    fn blackman_sinc_64_meets_its_passband_and_stopband_contract() {
        let pass = resampled_tone(6_400);
        let pass = &pass[128..pass.len() - 128];
        let expected_rms = 0.5 / 2.0_f64.sqrt();
        let pass_ratio = rms(pass) / expected_rms;
        assert!(
            (0.988_553..=1.011_58).contains(&pass_ratio),
            "{RESAMPLER_NAME} passband ratio {pass_ratio}"
        );

        let stop = resampled_tone(12_000);
        let stop = &stop[128..stop.len() - 128];
        let stop_ratio = rms(stop) / expected_rms;
        assert!(
            stop_ratio <= 0.001,
            "{RESAMPLER_NAME} stopband ratio {stop_ratio} exceeds -60 dB"
        );
    }

    #[test]
    fn clipping_is_counted_and_tpdf_is_seeded_per_sample() {
        let mut clipping = SoundMixer::new(config(8, 1)).expect("mixer");
        clipping.add(cue(&[0.75, -0.75], 0, 8)).expect("first");
        clipping.add(cue(&[0.75, -0.75], 0, 8)).expect("second");
        let clipped = clipping.mix(2).expect("mix");
        assert_eq!(clipped.audio.samples, [1.0, -1.0]);
        assert_eq!(clipped.clipped_samples, 2);

        let mut quiet = SoundMixer::new(config(8, 1)).expect("mixer");
        quiet
            .add(cue(&[0.001, 0.002, 0.003, 0.004], 0, 8))
            .expect("quiet cue");
        let quiet = quiet.mix(1).expect("mix");
        let a = quiet
            .wav_bytes(SampleFormat::S16, DitherPolicy::Tpdf { seed: 17 })
            .expect("dither");
        let b = quiet
            .wav_bytes(SampleFormat::S16, DitherPolicy::Tpdf { seed: 17 })
            .expect("dither");
        let c = quiet
            .wav_bytes(SampleFormat::S16, DitherPolicy::Tpdf { seed: 18 })
            .expect("dither");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(matches!(
            quiet.wav_bytes(SampleFormat::F32, DitherPolicy::Tpdf { seed: 17 }),
            Err(SoundError::DitherOnFloatOutput)
        ));
    }

    #[test]
    fn opposing_finite_overflows_are_a_typed_refusal_not_nan_pcm() {
        let mut mixer = SoundMixer::new(config(8, 1)).expect("mixer");
        for sample in [f32::MAX, -f32::MAX] {
            let mut explosive = cue(&[sample; 9], 0, 8);
            explosive.gain = Some(6_000.0);
            mixer.add(explosive).expect("finite gain");
        }
        for &kernel in MixKernel::ALL {
            assert!(matches!(
                mixer.mix_with_kernel(1, kernel),
                Err(SoundError::IndeterminateMixSample { index: 0 })
            ));
        }
    }

    fn tier_fixture(frames: usize) -> SoundMixer {
        let mut mixer = SoundMixer::new(config(48_000, 2)).expect("mixer");
        let source: Vec<f32> = (0..frames * 2)
            .map(|index| ((index % 257) as f32 - 128.0) * (1.0 / 4_096.0))
            .collect();
        for index in 0_u32..7 {
            let mut placed = SoundCue::new(
                audio(48_000, 2, SampleFormat::S24, &source),
                i64::from(index) * 3 - 5,
                48_000,
            );
            placed.gain = Some(-f64::from(index));
            placed.gain_to_background = (index % 2 == 0).then_some(-1.5);
            mixer.add(placed).expect("cue");
        }
        mixer
    }

    fn raw_frame_count(mixer: &SoundMixer) -> usize {
        let frames = mixer
            .cues
            .iter()
            .filter_map(|cue| {
                let end = i128::from(cue.start) + cue.frames as i128;
                (cue.frames > 0 && end > 0).then_some(end)
            })
            .max()
            .unwrap_or(0);
        usize::try_from(frames).expect("test fixture fits usize")
    }

    fn raw_scalar(mixer: &SoundMixer) -> Vec<f64> {
        let channels = usize::from(mixer.config.channels);
        let mut output = vec![0.0; raw_frame_count(mixer) * channels];
        mix_chunk_scalar(&mut output, 0, channels, &mixer.cues);
        output
    }

    fn raw_simd<const LANES: usize>(mixer: &SoundMixer) -> Vec<f64> {
        let channels = usize::from(mixer.config.channels);
        let mut output = vec![0.0; raw_frame_count(mixer) * channels];
        for cue in &mixer.cues {
            let Some(overlap) = cue_overlap(&mut output, 0, channels, cue).expect("test overlap")
            else {
                continue;
            };
            mix_overlap_simd::<LANES>(
                overlap.destination,
                overlap.source,
                cue.gain,
                cue.background_gain,
            );
        }
        output
    }

    fn bits(samples: &[f64]) -> Vec<u64> {
        samples.iter().map(|sample| sample.to_bits()).collect()
    }

    #[test]
    fn two_four_and_eight_lanes_are_the_scalar_definition_bit_for_bit() {
        let mixer = tier_fixture(4_111);
        let scalar = bits(&raw_scalar(&mixer));
        assert_eq!(bits(&raw_simd::<2>(&mixer)), scalar);
        assert_eq!(bits(&raw_simd::<4>(&mixer)), scalar);
        assert_eq!(bits(&raw_simd::<8>(&mixer)), scalar);
    }

    #[test]
    fn wav_bytes_are_identical_across_kernels_and_one_four_sixteen_threads() {
        let mut mixer = SoundMixer::new(config(48_000, 2)).expect("mixer");
        let source = tone(44_100, 997, 2_048);
        for index in 0..7 {
            let mut placed =
                SoundCue::new(audio(44_100, 1, SampleFormat::S24, &source), index * 3, 30);
            placed.gain = Some(-f64::from(index as u32));
            placed.gain_to_background = (index % 2 == 0).then_some(-1.5);
            mixer.add(placed).expect("cue");
        }
        let scalar = mixer.mix_with_kernel(1, MixKernel::Scalar).expect("scalar");
        let encode_s16 = |report: &MixReport| {
            report
                .wav_bytes(SampleFormat::S16, DitherPolicy::Tpdf { seed: 99 })
                .expect("wav")
        };
        let encode_f32 = |report: &MixReport| {
            report
                .wav_bytes(SampleFormat::F32, DitherPolicy::None)
                .expect("wav")
        };
        for &kernel in MixKernel::ALL {
            for threads in [1, 4, 16] {
                let report = mixer
                    .mix_with_kernel(threads, kernel)
                    .expect("kernel/thread matrix");
                assert_eq!(report.kernel, kernel);
                assert_eq!(encode_s16(&report), encode_s16(&scalar));
                assert_eq!(encode_f32(&report), encode_f32(&scalar));
            }
        }
    }

    #[test]
    fn click_on_frame_n_lands_on_the_exact_sample() {
        let mut mixer = SoundMixer::new(config(48_000, 1)).expect("mixer");
        mixer
            .add(SoundCue::new(
                audio(48_000, 1, SampleFormat::S16, &[1.0]),
                37,
                30,
            ))
            .expect("click");
        let report = mixer.mix(16).expect("mix");
        let expected = 37 * (48_000 / 30);
        assert_eq!(report.audio.samples.len(), expected + 1);
        assert!(report.audio.samples[..expected].iter().all(|&x| x == 0.0));
        assert_eq!(report.audio.samples[expected], 1.0);
    }

    #[test]
    fn malformed_inputs_and_resource_overruns_are_named() {
        assert!(matches!(
            SoundMixer::new(config(8, 3)),
            Err(SoundError::UnsupportedChannels { channels: 3 })
        ));
        let mut mixer = SoundMixer::new(MixerConfig {
            sample_rate: 8,
            channels: 1,
            channel_mask: None,
            max_output_frames: 4,
        })
        .expect("mixer");
        assert!(matches!(
            mixer.add(SoundCue::new(
                audio(8, 1, SampleFormat::F32, &[0.0; 5]),
                0,
                8
            )),
            Err(SoundError::OutputTooLong {
                frames: 5,
                max_frames: 4
            })
        ));
        assert!(matches!(mixer.mix(0), Err(SoundError::ZeroThreads)));
        assert!(matches!(
            mixer.mix(MAX_MIX_THREADS + 1),
            Err(SoundError::TooManyThreads { .. })
        ));

        let mut empty = SoundMixer::new(MixerConfig {
            sample_rate: 8,
            channels: 1,
            channel_mask: None,
            max_output_frames: 4,
        })
        .expect("mixer");
        empty
            .add(SoundCue::new(audio(8, 1, SampleFormat::F32, &[]), 100, 1))
            .expect("empty audio does not extend the timeline");
        assert!(empty.mix(1).expect("empty mix").audio.samples.is_empty());

        let mut bounded = SoundMixer::new(MixerConfig {
            sample_rate: u32::MAX,
            channels: 1,
            channel_mask: None,
            max_output_frames: 4,
        })
        .expect("mixer");
        assert!(matches!(
            bounded.add(SoundCue::new(
                audio(1, 1, SampleFormat::F32, &[0.0]),
                0,
                1
            )),
            Err(SoundError::OutputTooLong {
                frames,
                max_frames: 4
            }) if frames == u64::from(u32::MAX)
        ));
    }

    fn benchmark_mix(bench: &mut Bencher, frames: usize, kernel: MixKernel) {
        let mut mixer = tier_fixture(frames);
        for cue in &mut mixer.cues {
            cue.start = 0;
        }
        let output_bytes = frames
            .checked_mul(usize::from(mixer.config.channels))
            .and_then(|samples| samples.checked_mul(size_of::<f64>()))
            .expect("benchmark byte count");
        bench.bytes = u64::try_from(output_bytes).expect("benchmark byte count fits u64");
        bench.iter(|| {
            black_box(
                mixer
                    .mix_with_kernel(1, black_box(kernel))
                    .expect("benchmark mix"),
            );
        });
    }

    macro_rules! mix_bench {
        ($name:ident, $frames:expr, $kernel:expr) => {
            #[bench]
            fn $name(bench: &mut Bencher) {
                benchmark_mix(bench, $frames, $kernel);
            }
        };
    }

    mix_bench!(mix_scalar_0001, 1, MixKernel::Scalar);
    mix_bench!(mix_compiled_0001, 1, MixKernel::Compiled);
    mix_bench!(mix_scalar_0004, 4, MixKernel::Scalar);
    mix_bench!(mix_compiled_0004, 4, MixKernel::Compiled);
    mix_bench!(mix_scalar_0016, 16, MixKernel::Scalar);
    mix_bench!(mix_compiled_0016, 16, MixKernel::Compiled);
    mix_bench!(mix_scalar_0064, 64, MixKernel::Scalar);
    mix_bench!(mix_compiled_0064, 64, MixKernel::Compiled);
    mix_bench!(mix_scalar_0256, 256, MixKernel::Scalar);
    mix_bench!(mix_compiled_0256, 256, MixKernel::Compiled);
    mix_bench!(mix_scalar_4096, 4_096, MixKernel::Scalar);
    mix_bench!(mix_compiled_4096, 4_096, MixKernel::Compiled);
    mix_bench!(mix_scalar_65536, 65_536, MixKernel::Scalar);
    mix_bench!(mix_compiled_65536, 65_536, MixKernel::Compiled);
}
