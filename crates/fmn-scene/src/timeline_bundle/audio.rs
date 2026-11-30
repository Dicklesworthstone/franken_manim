//! FMTL/1 minors 2 and 4: immutable pictures plus an already mixed native PCM track.
//!
//! The nested picture document is verbatim minor 0, 1 or 3, not another audio
//! envelope. Its existing clock, camera codec and reconstruction law stay intact.
//! Minor 2 retains the original mono/stereo bytes; minor 4 records explicit
//! surround speaker identities in WAVE_FORMAT_EXTENSIBLE mask order.
use fmn_codec::ChannelLayout;
use fmn_hash::serial::{Limits, Reader, Schema, UnknownPolicy, Writer};

use super::{BundleReadError, DEFAULT_MAX_BUNDLE_BYTES, TimelineBundle, bundle_engine_version};

/// A mono/stereo sound-bearing FMTL document, containing one visual document.
pub const SOUNDTRACK_TIMELINE_BUNDLE_SCHEMA: Schema = Schema::new(*b"FMTL", 1, 0, 2);

/// A sound-bearing FMTL document with explicit surround speaker identities.
/// The visual document and normalized PCM are unchanged; a speaker mask follows
/// the channel count. Implicit mono/stereo continues to use minor 2.
pub const SURROUND_TIMELINE_BUNDLE_SCHEMA: Schema = Schema::new(*b"FMTL", 1, 0, 4);

/// A final, normalized Float32 soundtrack beginning at movie time zero.
///
/// No paths, codecs, source callbacks, gain commands or resampling instructions
/// survive export. The sample rate is independent of the picture FPS. Samples
/// are interleaved in increasing speaker-bit order; implicit mono/stereo retain
/// their conventional center/left-right order. A short track ends in silence
/// and a long track retains its tail. Consumers decide presentation duration
/// explicitly, never by resampling picture frames. All floats are finite in
/// [-1, 1], and zero is canonical.
#[derive(Debug, Clone, PartialEq)]
pub struct BundleSoundtrack {
    sample_rate: u32,
    channels: u16,
    channel_mask: Option<u32>,
    samples: Vec<f32>,
}

impl BundleSoundtrack {
    /// Adopt normalized mono/stereo PCM without copying it.
    /// No external asset is accessed. Use [`Self::new_with_layout`] for surround:
    /// a channel count alone cannot identify its speakers.
    ///
    /// # Errors
    /// Refuses invalid channel/rate/packing, non-finite or unclamped samples,
    /// and sample storage above the production bundle byte ceiling.
    pub fn new(
        sample_rate: u32,
        channels: u16,
        samples: Vec<f32>,
    ) -> Result<Self, BundleReadError> {
        Self::new_with_layout(sample_rate, channels, None, samples)
    }

    /// Adopt normalized PCM with the codec's explicitly supported speaker layout.
    ///
    /// Conventional mono/stereo masks (including zero) normalize to `None`,
    /// preserving their legacy envelope bytes. Surround requires a supported
    /// nonzero mask matching the channel count; samples stay in increasing
    /// speaker-bit order without remapping or mixing.
    ///
    /// # Errors
    /// Refuses unknown/mismatched speaker masks and the same sample, rate,
    /// packing and storage failures as [`Self::new`].
    pub fn new_with_layout(
        sample_rate: u32,
        channels: u16,
        channel_mask: Option<u32>,
        mut samples: Vec<f32>,
    ) -> Result<Self, BundleReadError> {
        let channel_mask = validate_layout(sample_rate, channels, channel_mask)?;
        if !samples.len().is_multiple_of(usize::from(channels)) {
            return Err(invalid("interleaved PCM must contain whole channel frames"));
        }
        if samples.len() > DEFAULT_MAX_BUNDLE_BYTES / 4 {
            return Err(invalid("PCM exceeds the bundle sample budget"));
        }
        for sample in &mut samples {
            if !sample.is_finite() || !(-1.0..=1.0).contains(sample) {
                return Err(invalid(
                    "PCM samples must be finite and normalized to [-1, 1]",
                ));
            }
            if *sample == 0.0 {
                *sample = 0.0;
            }
        }
        Ok(Self {
            sample_rate,
            channels,
            channel_mask,
            samples,
        })
    }

    /// Sample frames per second; independent of the picture clock.
    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    /// Number of interleaved speaker channels (one through eight).
    #[must_use]
    pub const fn channels(&self) -> u16 {
        self.channels
    }
    /// Explicit surround speaker mask, or `None` for conventional mono/stereo.
    /// Interleaved channel indices follow increasing speaker-bit order.
    #[must_use]
    pub const fn channel_mask(&self) -> Option<u32> {
        self.channel_mask
    }
    /// Count of complete sample frames, not interleaved channel samples.
    #[must_use]
    pub fn sample_frames(&self) -> u64 {
        (self.samples.len() / usize::from(self.channels)) as u64
    }
    /// The immutable canonical PCM, suitable for native output or host playback.
    #[must_use]
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }
    /// Copy exactly one half-open interval of the absolute sample-frame grid.
    ///
    /// The result starts at the requested sample, with silence where the source
    /// has ended. Only the requested interval is allocated, never its elapsed
    /// prefix. Channel order and every stored sample bit remain unchanged.
    /// `max_pcm_bytes` bounds the destination PCM, independently of the loaded
    /// source and container. No mix, resampling, quantization or clock executes.
    /// Convert picture boundaries with the caller's established rational clock.
    ///
    /// # Errors
    /// Refuses overflowing intervals, output above the smaller of the explicit
    /// PCM budget and the production ceiling, or a failed destination allocation.
    pub fn sample_window(
        &self,
        start: u64,
        frames: u64,
        max_pcm_bytes: usize,
    ) -> Result<Self, BundleReadError> {
        start
            .checked_add(frames)
            .ok_or_else(|| invalid("PCM window end overflow"))?;
        let count = pcm_sample_count(frames, self.channels, max_pcm_bytes)?;
        let mut samples = Vec::new();
        samples
            .try_reserve_exact(count)
            .map_err(|_| BundleReadError::AllocationFailed {
                context: "soundtrack window",
                requested: count,
            })?;
        if start < self.sample_frames() {
            let first = usize::try_from(start)
                .map_err(|_| invalid("PCM offset exceeds host width"))?
                .checked_mul(usize::from(self.channels))
                .ok_or_else(|| invalid("PCM offset exceeds host width"))?;
            let available = (self.samples.len() - first).min(count);
            samples.extend_from_slice(&self.samples[first..first + available]);
        }
        samples.resize(count, 0.0);
        Ok(Self {
            sample_rate: self.sample_rate,
            channels: self.channels,
            channel_mask: self.channel_mask,
            samples,
        })
    }

    /// Extend this owned soundtrack with silence to at least `minimum_frames`.
    ///
    /// Existing tails and sample bits survive. An already-long-enough buffer is
    /// transferred unchanged, without allocation or remapping through a mixer.
    /// The PCM budget applies to the complete result even when no padding is
    /// necessary. This is not a bound on other retained scene/container storage.
    ///
    /// # Errors
    /// Refuses the same size/allocation failures as [`Self::sample_window`].
    pub fn pad_to(
        mut self,
        minimum_frames: u64,
        max_pcm_bytes: usize,
    ) -> Result<Self, BundleReadError> {
        let count = pcm_sample_count(
            minimum_frames.max(self.sample_frames()),
            self.channels,
            max_pcm_bytes,
        )?;
        self.samples
            .try_reserve_exact(count - self.samples.len())
            .map_err(|_| BundleReadError::AllocationFailed {
                context: "soundtrack padding",
                requested: count,
            })?;
        self.samples.resize(count, 0.0);
        Ok(self)
    }

    /// Transfer PCM ownership to an audio-aware consumer without a second copy.
    #[must_use]
    pub fn into_samples(self) -> Vec<f32> {
        self.samples
    }
}

fn pcm_sample_count(
    frames: u64,
    channels: u16,
    max_pcm_bytes: usize,
) -> Result<usize, BundleReadError> {
    let limit = max_pcm_bytes.min(DEFAULT_MAX_BUNDLE_BYTES);
    let needed = frames
        .checked_mul(u64::from(channels))
        .and_then(|count| count.checked_mul(4))
        .and_then(|bytes| usize::try_from(bytes).ok())
        .unwrap_or(usize::MAX);
    if needed > limit {
        return Err(BundleReadError::Malformed(
            fmn_hash::SerialError::SizeLimit { needed, limit },
        ));
    }
    Ok(needed / 4)
}

fn invalid(reason: &'static str) -> BundleReadError {
    BundleReadError::Soundtrack(reason)
}

fn validate_layout(
    sample_rate: u32,
    channels: u16,
    channel_mask: Option<u32>,
) -> Result<Option<u32>, BundleReadError> {
    let layout = ChannelLayout::from_mask(channels, channel_mask).map_err(|_| {
        invalid("PCM channel count and speaker mask must name a supported channel layout")
    })?;
    if sample_rate == 0 || sample_rate.checked_mul(u32::from(channels) * 4).is_none() {
        return Err(invalid(
            "sample rate must be nonzero and fit a native Float32 PCM byte rate",
        ));
    }
    Ok((channels > 2).then_some(layout.mask()))
}

fn envelope_limits(max_bytes: usize) -> Limits {
    Limits {
        max_total: max_bytes.min(DEFAULT_MAX_BUNDLE_BYTES),
        max_field: DEFAULT_MAX_BUNDLE_BYTES,
    }
}

fn validate_picture_container(pictures: &[u8]) -> Result<(), BundleReadError> {
    let reader = Reader::open(
        pictures,
        SURROUND_TIMELINE_BUNDLE_SCHEMA,
        Limits::DEFAULT,
        UnknownPolicy::Strict,
    )
    .map_err(BundleReadError::Malformed)?;
    if matches!(reader.version().1, 2 | 4) {
        return Err(invalid("nested soundtrack envelopes are unsupported"));
    }
    Ok(())
}

/// Package an existing visual bundle and final PCM into one content-bound artifact.
///
/// The original visual bytes are unchanged. The only enlarged field limit is
/// the nested *document*: its own reader still enforces the original 64 MiB
/// snapshot-field bound. The complete envelope keeps the 256 MiB ceiling.
/// Export performs no scene work, filesystem access, decoding of media, or mix.
///
/// # Errors
/// Refuses invalid picture input, nesting, allocation or the explicit output cap.
/// Old strict readers reject an unknown audio minor rather than silently
/// omitting sound or interpreting surround samples as conventional stereo.
pub fn attach_bundle_soundtrack(
    pictures: &[u8],
    soundtrack: &BundleSoundtrack,
    max_bytes: usize,
) -> Result<Vec<u8>, BundleReadError> {
    // Refuse recursive audio envelopes before entering the shared visual reader.
    validate_picture_container(pictures)?;
    let identity = bundle_engine_version();
    let schema = if soundtrack.channel_mask.is_some() {
        SURROUND_TIMELINE_BUNDLE_SCHEMA
    } else {
        SOUNDTRACK_TIMELINE_BUNDLE_SCHEMA
    };
    let mut header = Writer::new(schema);
    header
        .put_str(&identity)
        .put_bytes(&[])
        .put_u32(soundtrack.sample_rate)
        .put_u16(soundtrack.channels);
    if let Some(mask) = soundtrack.channel_mask {
        header.put_u32(mask);
    }
    header.put_u64(soundtrack.sample_frames());
    let overhead = header.finish().map_err(BundleReadError::Malformed)?.len();
    let needed = soundtrack
        .samples
        .len()
        .checked_mul(4)
        .and_then(|n| n.checked_add(pictures.len()))
        .and_then(|n| n.checked_add(overhead))
        .unwrap_or(usize::MAX);
    let limit = max_bytes.min(DEFAULT_MAX_BUNDLE_BYTES);
    if needed > limit {
        return Err(BundleReadError::Malformed(
            fmn_hash::SerialError::SizeLimit { needed, limit },
        ));
    }
    TimelineBundle::from_bytes(pictures)?;
    let mut writer = Writer::with_limits(schema, envelope_limits(max_bytes));
    writer.put_str(&bundle_engine_version());
    writer.put_bytes(pictures);
    writer.put_u32(soundtrack.sample_rate);
    writer.put_u16(soundtrack.channels);
    if let Some(mask) = soundtrack.channel_mask {
        writer.put_u32(mask);
    }
    writer.put_u64(soundtrack.sample_frames());
    for &sample in &soundtrack.samples {
        writer.put_finite_f32(sample);
    }
    writer.finish().map_err(BundleReadError::Malformed)
}

pub(super) fn read_envelope(bytes: &[u8]) -> Result<TimelineBundle, BundleReadError> {
    // The caller already identified minor 2 or 4 with the strict reader.
    // Reopen with the document-sized field allowance only for this envelope.
    let mut reader = Reader::open(
        bytes,
        SURROUND_TIMELINE_BUNDLE_SCHEMA,
        envelope_limits(DEFAULT_MAX_BUNDLE_BYTES),
        UnknownPolicy::Strict,
    )
    .map_err(BundleReadError::Malformed)?;
    let wanted = reader.get_str().map_err(BundleReadError::Malformed)?;
    let found = bundle_engine_version();
    if wanted != found {
        return Err(BundleReadError::EngineMismatch {
            wanted: wanted.to_owned(),
            found,
        });
    }
    let pictures = reader.get_bytes().map_err(BundleReadError::Malformed)?;
    validate_picture_container(pictures)?;
    let sample_rate = reader.get_u32().map_err(BundleReadError::Malformed)?;
    let channels = reader.get_u16().map_err(BundleReadError::Malformed)?;
    let channel_mask = if reader.version().1 == 4 {
        Some(reader.get_u32().map_err(BundleReadError::Malformed)?)
    } else {
        None
    };
    let channel_mask = validate_layout(sample_rate, channels, channel_mask)?;
    if reader.version().1 == 4 && channel_mask.is_none() {
        return Err(invalid(
            "mono/stereo PCM must use the canonical minor-2 envelope",
        ));
    }
    let frames = reader.get_u64().map_err(BundleReadError::Malformed)?;
    let samples = frames
        .checked_mul(u64::from(channels))
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| invalid("PCM sample count exceeds the host width"))?;
    if samples.checked_mul(4) != Some(reader.remaining()) {
        return Err(invalid("PCM sample count does not match the exact payload"));
    }
    // Count and complete payload are verified before any input-sized allocation.
    let mut pcm = Vec::new();
    pcm.try_reserve_exact(samples)
        .map_err(|_| BundleReadError::AllocationFailed {
            context: "bundle soundtrack",
            requested: samples,
        })?;
    for _ in 0..samples {
        let sample = reader
            .get_finite_f32()
            .map_err(BundleReadError::Malformed)?;
        if !(-1.0..=1.0).contains(&sample) {
            return Err(invalid("PCM sample lies outside [-1, 1]"));
        }
        pcm.push(sample);
    }
    reader.finish().map_err(BundleReadError::Malformed)?;
    let mut bundle = TimelineBundle::from_bytes(pictures)?;
    bundle.soundtrack = Some(BundleSoundtrack {
        sample_rate,
        channels,
        channel_mask,
        samples: pcm,
    });
    Ok(bundle)
}

impl TimelineBundle {
    /// Whether this artifact requires audio-aware playback.
    #[must_use]
    pub const fn has_soundtrack(&self) -> bool {
        self.soundtrack.is_some()
    }
    /// Read the soundtrack without weakening picture-only playback admission.
    #[must_use]
    pub fn soundtrack(&self) -> Option<&BundleSoundtrack> {
        self.soundtrack.as_ref()
    }
    /// Explicitly assume responsibility for sound, leaving the visual document.
    ///
    /// Only after this transfer can ordinary picture/worker APIs be used. An
    /// audio-aware host schedules the returned PCM from movie time zero; a user
    /// intentionally exporting stills may explicitly discard it. Merely loading
    /// a sound-bearing artifact never authorizes silent playback.
    #[must_use]
    pub fn take_soundtrack(&mut self) -> Option<BundleSoundtrack> {
        self.soundtrack.take()
    }

    pub(super) fn require_picture_only(&self) -> Result<(), BundleReadError> {
        if self.soundtrack.is_some() {
            Err(BundleReadError::SoundtrackRequired)
        } else {
            Ok(())
        }
    }
}

impl crate::recording::RecordedSceneBundle {
    /// Attach final PCM and update the content digest without rebuilding scene
    /// captures. The format writer validates pictures and the combined limit.
    ///
    /// # Errors
    /// Preserves the shared soundtrack codec's named validation/resource errors.
    pub fn with_soundtrack(
        mut self,
        soundtrack: &BundleSoundtrack,
        max_bytes: usize,
    ) -> Result<Self, BundleReadError> {
        self.bytes = attach_bundle_soundtrack(&self.bytes, soundtrack, max_bytes)?;
        self.digest = fmn_hash::sha256(&self.bytes);
        Ok(self)
    }
}
