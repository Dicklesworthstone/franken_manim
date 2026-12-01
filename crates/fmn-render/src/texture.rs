//! Native texture decode and sampling policy (§10.6, fm-0gy).
//!
//! The policy is intentionally executable rather than prose around a platform
//! sampler:
//!
//! - PNG, JPEG and GIF decode only through `fmn-codec`;
//! - row zero and `v = 0` are the **top** row (D-23: no hidden v-flip);
//! - RGB is decoded to linear light before filtering;
//! - bilinear filtering happens on premultiplied linear RGBA, preventing
//!   transparent texel colour from bleeding into a visible edge;
//! - wrap is explicit per axis;
//! - non-native formats return a typed ffmpeg-capability refusal.

use fmn_codec::png::ColorIntent;
use fmn_codec::{JpegError, JpegLimits, PngError, PngLimits, decode_jpeg, decode_png};
use fmn_core::color::LinearRgba;
use fmn_hash::{Digest, Schema, Sha256, sha256};
use std::sync::atomic::{AtomicU64, Ordering};

/// Texture-source identity document.
const TEXTURE_SCHEMA: Schema = Schema::new(*b"FMNT", 1, 1, 0);

/// Hash caller-owned RGBA bytes as the canonical `FMNT` document without
/// materializing a second copy of the pixel payload.
///
/// This is byte-for-byte the framing emitted by [`fmn_hash::Writer`]: fixed
/// header, positional payload, inner document checksum, then the outer content
/// digest. Streaming matters because `Texture::from_rgba8` admits valid images
/// larger than the serializer's general-purpose field limit. Falling back to a
/// raw-pixel hash at that boundary would drop dimensions and transfer encoding
/// from the texture identity.
fn rgba_identity<'a>(
    width: u32,
    height: u32,
    encoding: TextureEncoding,
    rgba_len: usize,
    chunks: impl IntoIterator<Item = &'a [u8]>,
) -> Result<Digest, TextureError> {
    checked_rgba_layout(width, height, rgba_len)?;
    let rgba_len_u64 = u64::try_from(rgba_len).map_err(|_| TextureError::InvalidDimensions)?;
    let (encoding_tag, gamma) = match encoding {
        TextureEncoding::Srgb => (0u32, None),
        TextureEncoding::Linear => (1, None),
        TextureEncoding::Gamma(gamma) => (2, Some(gamma)),
    };
    let metadata_len = 4u64 + 4 + 4 + u64::from(gamma.is_some()) * 4 + 8;
    let payload_len = metadata_len
        .checked_add(rgba_len_u64)
        .ok_or(TextureError::InvalidDimensions)?;

    let mut document = Sha256::new();
    document.update(&TEXTURE_SCHEMA.magic);
    document.update(&TEXTURE_SCHEMA.id.to_le_bytes());
    document.update(&TEXTURE_SCHEMA.major.to_le_bytes());
    document.update(&TEXTURE_SCHEMA.minor.to_le_bytes());
    document.update(&0u16.to_le_bytes()); // flags
    document.update(&0u16.to_le_bytes()); // reserved
    document.update(&payload_len.to_le_bytes());
    document.update(&width.to_le_bytes());
    document.update(&height.to_le_bytes());
    document.update(&encoding_tag.to_le_bytes());
    if let Some(gamma) = gamma {
        document.update(&gamma.to_le_bytes());
    }
    document.update(&rgba_len_u64.to_le_bytes());

    let mut observed = 0usize;
    for chunk in chunks {
        observed = observed
            .checked_add(chunk.len())
            .ok_or(TextureError::InvalidDimensions)?;
        if observed > rgba_len {
            return Err(TextureError::InvalidDimensions);
        }
        document.update(chunk);
    }
    if observed != rgba_len {
        return Err(TextureError::InvalidDimensions);
    }

    let checksum = document.clone().finalize();
    document.update(checksum.as_bytes());
    Ok(document.finalize())
}

/// Where decoded rows and normalized UV coordinates begin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureOrientation {
    /// Row zero is top and `v = 0` samples that row.
    TopLeft,
}

/// FrankenManim has one output-oriented texture convention.
pub const TEXTURE_ORIENTATION: TextureOrientation = TextureOrientation::TopLeft;

/// How a normalized coordinate outside `[0, 1]` addresses texels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureWrap {
    /// Repeat every integer interval, matching the Reference texture default.
    Repeat,
    /// Pin to the outer texel.
    ClampToEdge,
    /// Repeat while reflecting every other interval.
    MirroredRepeat,
}

/// Per-axis texture sampling policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SamplerPolicy {
    /// Horizontal addressing.
    pub wrap_u: TextureWrap,
    /// Vertical addressing.
    pub wrap_v: TextureWrap,
}

impl Default for SamplerPolicy {
    fn default() -> Self {
        Self {
            wrap_u: TextureWrap::Repeat,
            wrap_v: TextureWrap::Repeat,
        }
    }
}

/// Color transfer declared or assumed for input samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureEncoding {
    /// IEC sRGB transfer.
    Srgb,
    /// Already-linear samples.
    Linear,
    /// PNG `gAMA`, stored as gamma × 100000.
    Gamma(u32),
}

/// Native decoder and provenance path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextureSource {
    /// PNG with an explicit sRGB chunk and its rendering-intent byte.
    PngSrgb(u8),
    /// PNG with only a `gAMA` chunk.
    PngGamma(u32),
    /// PNG with neither transfer chunk; project policy assumes sRGB.
    PngAssumedSrgb,
    /// GIF first raster on its logical screen, assumed sRGB.
    Gif,
    /// JPEG; decoded RGB is assumed sRGB.
    Jpeg {
        /// Whether SOF2 progressive coding was used.
        progressive: bool,
        /// EXIF orientation already applied by fmn-codec.
        orientation: u8,
    },
    /// Caller-provided RGBA bytes.
    Rgba8(TextureEncoding),
    /// Caller-provided premultiplied linear `f32` texels, kept as given.
    PremultipliedLinear,
}

/// Resource budgets declared before decoding untrusted texture input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureLimits {
    /// Maximum decoded pixels.
    pub max_pixels: u64,
    /// Maximum PNG chunk count.
    pub max_png_chunks: usize,
}

impl Default for TextureLimits {
    fn default() -> Self {
        let png = PngLimits::default();
        Self {
            max_pixels: png.max_pixels,
            max_png_chunks: png.max_chunks,
        }
    }
}

/// Why an image could not become a native texture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextureError {
    /// Native PNG refusal.
    Png(PngError),
    /// Native GIF refusal.
    Gif(fmn_codec::GifDecodeError),
    /// Native JPEG refusal.
    Jpeg(JpegError),
    /// Dimensions and RGBA payload length disagree.
    RgbaLength {
        /// Bytes required by the dimensions.
        expected: usize,
        /// Bytes supplied.
        got: usize,
    },
    /// Dimensions are empty or overflow addressable storage.
    InvalidDimensions,
    /// Decoded texel storage could not be reserved.
    AllocationFailed {
        /// Linear-premultiplied texels requested.
        pixels: u64,
    },
    /// The format is outside the native PNG/JPEG/GIF set.
    RequiresFfmpeg {
        /// Lowercase extension or `unknown`.
        format: String,
    },
    /// Premultiplied texels and dimensions disagree.
    TexelCount {
        /// Texels required by the dimensions.
        expected: usize,
        /// Texels supplied.
        got: usize,
    },
    /// A premultiplied texel is not a colour: a component is not finite, a
    /// colour component is negative, or alpha is outside `[0, 1]`.
    InvalidTexel {
        /// The texel's index, row-major from the top row.
        index: usize,
    },
}

impl std::fmt::Display for TextureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gif(error) => write!(f, "gif texture decode failed: {error}"),
            Self::Png(error) => write!(f, "png texture decode failed: {error}"),
            Self::Jpeg(error) => write!(f, "jpeg texture decode failed: {error}"),
            Self::RgbaLength { expected, got } => {
                write!(
                    f,
                    "rgba texture has {got} bytes, dimensions require {expected}"
                )
            }
            Self::InvalidDimensions => {
                f.write_str("texture dimensions must be nonzero and addressable")
            }
            Self::AllocationFailed { pixels } => {
                write!(f, "could not reserve {pixels} decoded texture texels")
            }
            Self::RequiresFfmpeg { format } => write!(
                f,
                "{format} texture requires the optional ffmpeg image-transcode capability; \
                 convert to PNG/JPEG/GIF or enable ffmpeg"
            ),
            Self::TexelCount { expected, got } => write!(
                f,
                "premultiplied texture has {got} texels, dimensions require {expected}"
            ),
            Self::InvalidTexel { index } => write!(
                f,
                "premultiplied texel {index} is not finite, has a negative colour component, \
                 or has alpha outside [0, 1]"
            ),
        }
    }
}

impl std::error::Error for TextureError {}

impl From<PngError> for TextureError {
    fn from(error: PngError) -> Self {
        Self::Png(error)
    }
}

impl From<JpegError> for TextureError {
    fn from(error: JpegError) -> Self {
        Self::Jpeg(error)
    }
}

/// The content address of premultiplied linear texels: the texture schema's
/// header, the dimensions, transfer tag 3 (premultiplied linear `f32`), the
/// payload length and every component's little-endian bytes, sealed by its
/// own checksum as `rgba_identity` seals RGBA bytes.
fn texel_identity(width: u32, height: u32, texels: &[[f32; 4]]) -> Result<Digest, TextureError> {
    const TEXELS_PER_CHUNK: usize = 256;
    let payload_bytes = u64::try_from(texels.len())
        .ok()
        .and_then(|count| count.checked_mul(16))
        .ok_or(TextureError::InvalidDimensions)?;
    let metadata_len = 4u64 + 4 + 4 + 8;
    let payload_len = metadata_len
        .checked_add(payload_bytes)
        .ok_or(TextureError::InvalidDimensions)?;

    let mut document = Sha256::new();
    document.update(&TEXTURE_SCHEMA.magic);
    document.update(&TEXTURE_SCHEMA.id.to_le_bytes());
    document.update(&TEXTURE_SCHEMA.major.to_le_bytes());
    document.update(&TEXTURE_SCHEMA.minor.to_le_bytes());
    document.update(&0u16.to_le_bytes()); // flags
    document.update(&0u16.to_le_bytes()); // reserved
    document.update(&payload_len.to_le_bytes());
    document.update(&width.to_le_bytes());
    document.update(&height.to_le_bytes());
    document.update(&3u32.to_le_bytes());
    document.update(&payload_bytes.to_le_bytes());
    let mut bytes = [0u8; 16 * TEXELS_PER_CHUNK];
    for chunk in texels.chunks(TEXELS_PER_CHUNK) {
        for (texel, out) in chunk.iter().zip(bytes.as_chunks_mut::<16>().0) {
            for (component, slot) in texel.iter().zip(out.as_chunks_mut::<4>().0) {
                *slot = component.to_le_bytes();
            }
        }
        document.update(&bytes[..chunk.len() * 16]);
    }

    let checksum = document.clone().finalize();
    document.update(checksum.as_bytes());
    Ok(document.finalize())
}

/// The identity of premultiplied linear texels built without hashing them
/// ([`Texture::from_premultiplied_linear_unhashed`]): the texture schema's
/// header, the dimensions, transfer tag 4 (premultiplied linear `f32`,
/// unhashed) and the build's number in this process, sealed by its own
/// checksum as [`texel_identity`] seals its texels. No two builds in a
/// process share one, and none equals a content address, whose transfer tag
/// differs.
fn build_identity(width: u32, height: u32) -> Digest {
    static BUILDS: AtomicU64 = AtomicU64::new(0);
    let build = BUILDS.fetch_add(1, Ordering::Relaxed);
    let payload_len = 4u64 + 4 + 4 + 8;

    let mut document = Sha256::new();
    document.update(&TEXTURE_SCHEMA.magic);
    document.update(&TEXTURE_SCHEMA.id.to_le_bytes());
    document.update(&TEXTURE_SCHEMA.major.to_le_bytes());
    document.update(&TEXTURE_SCHEMA.minor.to_le_bytes());
    document.update(&0u16.to_le_bytes()); // flags
    document.update(&0u16.to_le_bytes()); // reserved
    document.update(&payload_len.to_le_bytes());
    document.update(&width.to_le_bytes());
    document.update(&height.to_le_bytes());
    document.update(&4u32.to_le_bytes());
    document.update(&build.to_le_bytes());

    let checksum = document.clone().finalize();
    document.update(checksum.as_bytes());
    document.finalize()
}

/// The checks [`Texture::from_premultiplied_linear`] and
/// [`Texture::from_premultiplied_linear_unhashed`] make of their texels.
fn check_premultiplied_texels(
    width: u32,
    height: u32,
    texels: &[[f32; 4]],
) -> Result<(), TextureError> {
    let expected = u64::from(width)
        .checked_mul(u64::from(height))
        .filter(|&count| count > 0)
        .and_then(|count| usize::try_from(count).ok())
        .ok_or(TextureError::InvalidDimensions)?;
    if texels.len() != expected {
        return Err(TextureError::TexelCount {
            expected,
            got: texels.len(),
        });
    }
    if let Some(index) = texels.iter().position(|&[r, g, b, a]| {
        ![r, g, b, a].iter().all(|component| component.is_finite())
            || r < 0.0
            || g < 0.0
            || b < 0.0
            || !(0.0..=1.0).contains(&a)
    }) {
        return Err(TextureError::InvalidTexel { index });
    }
    Ok(())
}

fn checked_rgba_layout(width: u32, height: u32, rgba_len: usize) -> Result<usize, TextureError> {
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or(TextureError::InvalidDimensions)?;
    if pixels == 0 {
        return Err(TextureError::InvalidDimensions);
    }
    let expected_u64 = pixels
        .checked_mul(4)
        .ok_or(TextureError::InvalidDimensions)?;
    let expected = usize::try_from(expected_u64).map_err(|_| TextureError::InvalidDimensions)?;
    if rgba_len != expected {
        return Err(TextureError::RgbaLength {
            expected,
            got: rgba_len,
        });
    }
    usize::try_from(pixels).map_err(|_| TextureError::InvalidDimensions)
}

fn allocate_texels(pixels: usize) -> Result<Vec<[f32; 4]>, TextureError> {
    let mut texels = Vec::new();
    texels
        .try_reserve_exact(pixels)
        .map_err(|_| TextureError::AllocationFailed {
            pixels: u64::try_from(pixels).unwrap_or(u64::MAX),
        })?;
    Ok(texels)
}

/// Immutable, output-oriented, premultiplied-linear texture.
#[derive(Debug, Clone, PartialEq)]
pub struct Texture {
    width: u32,
    height: u32,
    /// Premultiplied linear RGBA. Filtering this representation makes alpha
    /// edges associative with the compositor.
    texels: Vec<[f32; 4]>,
    source: TextureSource,
    digest: Digest,
}

impl Texture {
    /// Decode PNG/JPEG/GIF by magic. Other formats name the ffmpeg capability.
    pub fn decode(name: &str, bytes: &[u8], limits: TextureLimits) -> Result<Self, TextureError> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            let decoded = decode_png(
                bytes,
                &PngLimits {
                    max_pixels: limits.max_pixels,
                    max_chunks: limits.max_png_chunks,
                },
            )?;
            let (encoding, source) = match decoded.intent {
                ColorIntent::Srgb { intent } => {
                    (TextureEncoding::Srgb, TextureSource::PngSrgb(intent))
                }
                ColorIntent::Gamma { gamma_100000 } => (
                    TextureEncoding::Gamma(gamma_100000),
                    TextureSource::PngGamma(gamma_100000),
                ),
                ColorIntent::AssumedSrgb => (TextureEncoding::Srgb, TextureSource::PngAssumedSrgb),
            };
            return Self::from_parts(
                decoded.width,
                decoded.height,
                &decoded.rgba,
                encoding,
                source,
                sha256(bytes),
            );
        }
        if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            let decoded = fmn_codec::decode_gif(bytes, 64 * 1024 * 1024, limits.max_pixels)
                .map_err(TextureError::Gif)?;
            return Self::from_parts(
                decoded.width,
                decoded.height,
                &decoded.rgba,
                TextureEncoding::Srgb,
                TextureSource::Gif,
                sha256(bytes),
            );
        }
        if bytes.starts_with(&[0xff, 0xd8]) {
            let decoded = decode_jpeg(
                bytes,
                &JpegLimits {
                    max_pixels: limits.max_pixels,
                },
            )?;
            return Self::from_parts(
                decoded.width,
                decoded.height,
                &decoded.rgba,
                TextureEncoding::Srgb,
                TextureSource::Jpeg {
                    progressive: decoded.progressive,
                    orientation: decoded.orientation,
                },
                sha256(bytes),
            );
        }
        Err(TextureError::RequiresFfmpeg {
            format: extension(name),
        })
    }

    /// Build from tight, top-row-first RGBA8.
    pub fn from_rgba8(
        width: u32,
        height: u32,
        rgba: &[u8],
        encoding: TextureEncoding,
    ) -> Result<Self, TextureError> {
        let digest = rgba_identity(width, height, encoding, rgba.len(), std::iter::once(rgba))?;
        Self::from_parts(
            width,
            height,
            rgba,
            encoding,
            TextureSource::Rgba8(encoding),
            digest,
        )
    }

    /// Build from premultiplied linear RGBA texels, top row first: the
    /// representation the samplers filter, kept exactly as given, with no
    /// transfer function and no 8-bit quantization. For textures computed at
    /// run time, such as a data field's colours.
    ///
    /// # Errors
    /// [`TextureError::InvalidDimensions`] for empty or unaddressable
    /// dimensions; [`TextureError::TexelCount`] when `texels` is not
    /// `width × height` long; [`TextureError::InvalidTexel`] for a component
    /// that is not finite, a negative colour component, or an alpha outside
    /// `[0, 1]`.
    pub fn from_premultiplied_linear(
        width: u32,
        height: u32,
        texels: Vec<[f32; 4]>,
    ) -> Result<Self, TextureError> {
        check_premultiplied_texels(width, height, &texels)?;
        let digest = texel_identity(width, height, &texels)?;
        Ok(Self {
            width,
            height,
            texels,
            source: TextureSource::PremultipliedLinear,
            digest,
        })
    }

    /// [`Texture::from_premultiplied_linear`] without hashing the texels,
    /// for a texture rebuilt at run time, such as a simulation's field
    /// coloured afresh every step, where hashing every texel can cost more
    /// than computing them.
    ///
    /// The texture is that constructor's in every texel, size and
    /// [`Texture::source`]. Only its [`Texture::digest`] differs: it is unique
    /// to this build rather than a content address. A clone shares it, and no
    /// other texture has it, even one built from equal texels, so this
    /// texture compares unequal to every other build. The Metal 3D route
    /// therefore keeps this texture's texels on the device while the next
    /// frame samples it or a clone of it, as it does for a content address.
    /// A texture rebuilt from equal texels is uploaded again.
    ///
    /// # Errors
    /// As [`Texture::from_premultiplied_linear`], for the same texels.
    pub fn from_premultiplied_linear_unhashed(
        width: u32,
        height: u32,
        texels: Vec<[f32; 4]>,
    ) -> Result<Self, TextureError> {
        check_premultiplied_texels(width, height, &texels)?;
        Ok(Self {
            width,
            height,
            texels,
            source: TextureSource::PremultipliedLinear,
            digest: build_identity(width, height),
        })
    }

    fn from_parts(
        width: u32,
        height: u32,
        rgba: &[u8],
        encoding: TextureEncoding,
        source: TextureSource,
        digest: Digest,
    ) -> Result<Self, TextureError> {
        let pixels = checked_rgba_layout(width, height, rgba.len())?;
        let mut texels = allocate_texels(pixels)?;
        for pixel in rgba.as_chunks::<4>().0 {
            let alpha = f64::from(pixel[3]) / 255.0;
            let decode = |byte: u8| decode_channel(f64::from(byte) / 255.0, encoding);
            texels.push([
                (decode(pixel[0]) * alpha) as f32,
                (decode(pixel[1]) * alpha) as f32,
                (decode(pixel[2]) * alpha) as f32,
                alpha as f32,
            ]);
        }
        Ok(Self {
            width,
            height,
            texels,
            source,
            digest,
        })
    }

    /// Width in texels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Height in texels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Decoder/color-intent provenance.
    #[must_use]
    pub const fn source(&self) -> TextureSource {
        self.source
    }

    /// Content address of the encoded input plus dimensions/transfer metadata;
    /// for a texture from [`Texture::from_premultiplied_linear_unhashed`], an
    /// identity unique to its build. Either way, textures with equal digests
    /// have equal texels.
    #[must_use]
    pub const fn digest(&self) -> Digest {
        self.digest
    }

    /// The one orientation convention.
    #[must_use]
    pub const fn orientation(&self) -> TextureOrientation {
        TEXTURE_ORIENTATION
    }

    /// The premultiplied linear texels, top row first, as the samplers
    /// filter them (the Metal 3D route uploads these).
    #[cfg(feature = "metal")]
    pub(crate) fn premultiplied_texels(&self) -> &[[f32; 4]] {
        &self.texels
    }

    /// Read one exact texel as straight linear RGBA.
    #[must_use]
    pub fn texel(&self, x: u32, y: u32) -> Option<LinearRgba> {
        if x >= self.width || y >= self.height {
            return None;
        }
        Some(unpremultiply(self.texels[(y * self.width + x) as usize]))
    }

    /// Bilinear sample at normalized, top-left-origin UV.
    ///
    /// Coordinates name texture edges, like a GPU sampler: the centre of
    /// texel `(x, y)` is `((x + 0.5) / width, (y + 0.5) / height)`.
    #[must_use]
    pub fn sample(&self, uv: [f64; 2], policy: SamplerPolicy) -> LinearRgba {
        if !uv.iter().all(|component| component.is_finite()) {
            return LinearRgba {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            };
        }
        let x = texel_coordinate(uv[0], self.width, policy.wrap_u);
        let y = texel_coordinate(uv[1], self.height, policy.wrap_v);
        let x0 = floor_to_i64(x);
        let y0 = floor_to_i64(y);
        let fx = x - x0 as f64;
        let fy = y - y0 as f64;
        let x1 = x0.saturating_add(1);
        let y1 = y0.saturating_add(1);
        let a = self.wrapped_texel(x0, y0, policy);
        let b = self.wrapped_texel(x1, y0, policy);
        let c = self.wrapped_texel(x0, y1, policy);
        let d = self.wrapped_texel(x1, y1, policy);
        let top = lerp4(a, b, fx);
        let bottom = lerp4(c, d, fx);
        unpremultiply(lerp4(top, bottom, fy))
    }

    fn wrapped_texel(&self, x: i64, y: i64, policy: SamplerPolicy) -> [f32; 4] {
        let x = wrap_index(x, self.width, policy.wrap_u);
        let y = wrap_index(y, self.height, policy.wrap_v);
        self.texels[(y * self.width + x) as usize]
    }
}

fn extension(name: &str) -> String {
    let extension = std::path::Path::new(name)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .filter(|value| !value.is_empty())
        .map(str::to_ascii_lowercase);
    extension.unwrap_or_else(|| "unknown".to_owned())
}

fn decode_channel(encoded: f64, encoding: TextureEncoding) -> f64 {
    match encoding {
        TextureEncoding::Srgb => fmn_frame::transfer::srgb_decode(encoded),
        TextureEncoding::Linear => encoded,
        TextureEncoding::Gamma(gamma_100000) => {
            if gamma_100000 == 0 {
                0.0
            } else {
                fmn_dmath::pow(encoded, 100_000.0 / f64::from(gamma_100000))
            }
        }
    }
}

// Preserve the established arithmetic while half-texel positions are
// representable. Beyond 2^52, multiplying first can lose the half-texel
// offset, saturate the integer index, or overflow even for a finite UV.
// Reduce only that large-coordinate case before scaling; signed remainders
// preserve phase without an extra rounding, and wrap_index handles negatives.
fn texel_coordinate(coordinate: f64, size: u32, wrap: TextureWrap) -> f64 {
    let scaled = coordinate * f64::from(size);
    if scaled.abs() < 4_503_599_627_370_496.0 {
        return scaled - 0.5;
    }
    let bounded = match wrap {
        TextureWrap::ClampToEdge => coordinate.clamp(0.0, 1.0),
        TextureWrap::Repeat => coordinate % 1.0,
        TextureWrap::MirroredRepeat => coordinate % 2.0,
    };
    bounded * f64::from(size) - 0.5
}

fn floor_to_i64(value: f64) -> i64 {
    let floor = value.floor();
    if floor <= i64::MIN as f64 {
        i64::MIN
    } else if floor >= i64::MAX as f64 {
        i64::MAX
    } else {
        floor as i64
    }
}

fn wrap_index(index: i64, size: u32, wrap: TextureWrap) -> u32 {
    let size = i64::from(size);
    match wrap {
        TextureWrap::ClampToEdge => index.clamp(0, size - 1) as u32,
        TextureWrap::Repeat => index.rem_euclid(size) as u32,
        TextureWrap::MirroredRepeat => {
            let period = size.saturating_mul(2);
            let value = index.rem_euclid(period);
            if value < size {
                value as u32
            } else {
                (period - 1 - value) as u32
            }
        }
    }
}

fn lerp4(a: [f32; 4], b: [f32; 4], alpha: f64) -> [f32; 4] {
    let alpha = alpha as f32;
    let mut result = [0.0f32; 4];
    for index in 0..4 {
        result[index] = a[index] + (b[index] - a[index]) * alpha;
    }
    result
}

fn unpremultiply(value: [f32; 4]) -> LinearRgba {
    let alpha = f64::from(value[3]);
    if alpha <= 0.0 {
        return LinearRgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        };
    }
    LinearRgba {
        r: f64::from(value[0]) / alpha,
        g: f64::from(value[1]) / alpha,
        b: f64::from(value[2]) / alpha,
        a: alpha,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fmn_hash::{Limits, Writer};

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 2e-6
    }

    #[test]
    fn premultiplied_linear_texels_are_kept_and_sampled_as_given() {
        // Values an 8-bit linear texture would round to zero, and a
        // half-covered texel.
        let texels = vec![
            [0.0006, 0.0009, 0.0024, 1.0],
            [0.25, 0.125, 0.0625, 0.5],
            [0.0, 0.0, 0.0, 0.0],
            [0.9, 0.8, 0.7, 1.0],
        ];
        let texture =
            Texture::from_premultiplied_linear(2, 2, texels.clone()).expect("valid texels");
        assert_eq!(texture.source(), TextureSource::PremultipliedLinear);
        assert_eq!((texture.width(), texture.height()), (2, 2));
        assert_eq!(texture.texels, texels, "stored exactly");
        let dark = texture.texel(0, 0).expect("texel");
        assert_eq!(
            [dark.r, dark.g, dark.b, dark.a],
            [0.0006_f32, 0.0009, 0.0024, 1.0].map(f64::from)
        );
        let half = texture.texel(1, 0).expect("texel");
        assert!(close(half.r, 0.5) && close(half.g, 0.25) && close(half.b, 0.125));
        assert!(close(half.a, 0.5));
        // Between the top texels: the premultiplied mean, unpremultiplied.
        let between = texture.sample([0.5, 0.25], SamplerPolicy::default());
        let alpha = (1.0 + 0.5) / 2.0;
        assert!(close(between.a, alpha));
        assert!(close(
            between.r,
            (f64::from(0.0006_f32) + 0.25) / 2.0 / alpha
        ));
    }

    #[test]
    fn premultiplied_linear_texels_must_be_colours_of_the_given_shape() {
        let opaque = [0.1, 0.2, 0.3, 1.0];
        assert_eq!(
            Texture::from_premultiplied_linear(0, 2, Vec::new()),
            Err(TextureError::InvalidDimensions)
        );
        assert_eq!(
            Texture::from_premultiplied_linear(2, 2, vec![opaque; 3]),
            Err(TextureError::TexelCount {
                expected: 4,
                got: 3
            })
        );
        for (bad, why) in [
            ([f32::NAN, 0.0, 0.0, 1.0], "not finite"),
            ([0.0, f32::INFINITY, 0.0, 1.0], "infinite"),
            ([0.0, 0.0, -0.001, 1.0], "negative"),
            ([0.0, 0.0, 0.0, 1.5], "alpha above one"),
            ([0.0, 0.0, 0.0, -0.5], "alpha below zero"),
        ] {
            let mut texels = vec![opaque; 4];
            texels[2] = bad;
            assert_eq!(
                Texture::from_premultiplied_linear(2, 2, texels),
                Err(TextureError::InvalidTexel { index: 2 }),
                "{why}"
            );
        }
    }

    #[test]
    fn premultiplied_linear_identity_follows_every_texel_and_the_shape() {
        let texels: Vec<[f32; 4]> = (0..600)
            .map(|index| {
                let value = index as f32 / 600.0;
                [value * 0.5, value * 0.25, value * 0.125, 0.5]
            })
            .collect();
        let digest = |width: u32, height: u32, texels: Vec<[f32; 4]>| {
            Texture::from_premultiplied_linear(width, height, texels)
                .expect("valid texels")
                .digest()
        };
        let base = digest(30, 20, texels.clone());
        assert_eq!(base, digest(30, 20, texels.clone()), "stable");
        assert_ne!(base, digest(20, 30, texels.clone()), "the shape counts");
        // The last texel sits in the third hashing chunk.
        let mut last = texels.clone();
        last[599][3] = 0.25;
        assert_ne!(base, digest(30, 20, last), "every texel counts");
        let mut bits = texels;
        bits[0][0] = f32::from_bits(bits[0][0].to_bits() + 1);
        assert_ne!(base, digest(30, 20, bits), "every bit counts");
    }

    #[test]
    fn unhashed_premultiplied_texels_are_the_hashed_texture_but_for_its_digest() {
        // FrankenLife FL-033. The oracle is `from_premultiplied_linear`:
        // the same texels, size, source, samples and refusals; only the
        // digest is the build's own.
        let texels: Vec<[f32; 4]> = (0..600)
            .map(|index| {
                let value = index as f32 / 600.0;
                [value * 0.5, value * 0.25, value * 0.125, 0.5]
            })
            .collect();
        let hashed = Texture::from_premultiplied_linear(30, 20, texels.clone()).expect("valid");
        let unhashed =
            Texture::from_premultiplied_linear_unhashed(30, 20, texels.clone()).expect("valid");
        assert_eq!(unhashed.texels, hashed.texels, "the texels, exactly");
        assert_eq!(
            (unhashed.width(), unhashed.height(), unhashed.source()),
            (hashed.width(), hashed.height(), hashed.source())
        );
        for uv in [[0.0, 0.0], [0.37, 0.81], [0.999, 0.5], [-0.25, 1.75]] {
            let policy = policy(TextureWrap::Repeat);
            assert_eq!(
                unhashed.sample(uv, policy),
                hashed.sample(uv, policy),
                "{uv:?}"
            );
        }

        // The digest is the build's: a clone keeps it, and no other build
        // has it, even of equal texels; it is never the content address.
        assert_ne!(
            unhashed.digest(),
            hashed.digest(),
            "not the content address"
        );
        assert_eq!(
            unhashed.clone().digest(),
            unhashed.digest(),
            "a clone keeps it"
        );
        assert_eq!(unhashed.clone(), unhashed);
        let again =
            Texture::from_premultiplied_linear_unhashed(30, 20, texels.clone()).expect("valid");
        assert_ne!(again.digest(), unhashed.digest(), "each build its own");
        assert_ne!(again, unhashed, "so builds compare unequal");
        let digests: std::collections::HashSet<_> = (0..64)
            .map(|_| {
                Texture::from_premultiplied_linear_unhashed(30, 20, texels.clone())
                    .expect("valid")
                    .digest()
            })
            .collect();
        assert_eq!(digests.len(), 64, "64 builds, 64 digests");

        // Every refusal is the hashed constructor's.
        let opaque = [0.1, 0.2, 0.3, 1.0];
        let mut refused = vec![
            (0, 2, Vec::new()),
            (2, 0, Vec::new()),
            (2, 2, vec![opaque; 3]),
        ];
        for bad in [
            [f32::NAN, 0.0, 0.0, 1.0],
            [0.0, f32::INFINITY, 0.0, 1.0],
            [0.0, 0.0, -0.001, 1.0],
            [0.0, 0.0, 0.0, 1.5],
            [0.0, 0.0, 0.0, -0.5],
        ] {
            let mut texels = vec![opaque; 4];
            texels[2] = bad;
            refused.push((2, 2, texels));
        }
        for (width, height, texels) in refused {
            let expected = Texture::from_premultiplied_linear(width, height, texels.clone())
                .expect_err("refused");
            assert_eq!(
                Texture::from_premultiplied_linear_unhashed(width, height, texels),
                Err(expected),
                "{width} x {height}"
            );
        }
    }

    fn policy(wrap: TextureWrap) -> SamplerPolicy {
        SamplerPolicy {
            wrap_u: wrap,
            wrap_v: wrap,
        }
    }

    fn matrix() -> Texture {
        // Top row: red, green. Bottom row: blue, white.
        Texture::from_rgba8(
            2,
            2,
            &[
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
            TextureEncoding::Linear,
        )
        .expect("valid matrix")
    }

    fn legacy_in_envelope_identity(
        width: u32,
        height: u32,
        rgba: &[u8],
        encoding: TextureEncoding,
    ) -> Digest {
        let mut writer = Writer::new(TEXTURE_SCHEMA);
        writer.put_u32(width);
        writer.put_u32(height);
        match encoding {
            TextureEncoding::Srgb => {
                writer.put_u32(0);
            }
            TextureEncoding::Linear => {
                writer.put_u32(1);
            }
            TextureEncoding::Gamma(gamma) => {
                writer.put_u32(2);
                writer.put_u32(gamma);
            }
        }
        writer.put_bytes(rgba);
        sha256(&writer.finish().expect("small identity document"))
    }

    #[test]
    fn streaming_rgba_identity_preserves_in_envelope_document_digests() {
        let rgba = [0, 1, 2, 3, 4, 5, 6, 7];
        for encoding in [
            TextureEncoding::Srgb,
            TextureEncoding::Linear,
            TextureEncoding::Gamma(45_455),
        ] {
            let texture = Texture::from_rgba8(2, 1, &rgba, encoding).expect("valid texture");
            assert_eq!(
                texture.digest(),
                legacy_in_envelope_identity(2, 1, &rgba, encoding)
            );
        }
    }

    #[test]
    fn over_envelope_rgba_identity_still_binds_transfer_semantics() {
        const CHUNK_BYTES: usize = 1 << 20;
        const CHUNKS: usize = 65;
        const WIDTH: u32 = 4096;
        const HEIGHT: u32 = 4160;
        let block = vec![0xa5; CHUNK_BYTES];
        let rgba_len = CHUNK_BYTES * CHUNKS;
        assert!(rgba_len > Limits::DEFAULT.max_field);
        assert_eq!(
            u64::try_from(rgba_len).expect("fixture length fits"),
            u64::from(WIDTH) * u64::from(HEIGHT) * 4
        );

        let digest = |encoding| {
            rgba_identity(
                WIDTH,
                HEIGHT,
                encoding,
                rgba_len,
                (0..CHUNKS).map(|_| block.as_slice()),
            )
            .expect("streamed identity")
        };
        assert_ne!(
            digest(TextureEncoding::Linear),
            digest(TextureEncoding::Srgb),
            "the old over-limit raw-pixel fallback erased this distinction"
        );
    }

    #[test]
    fn invalid_rgba_layout_is_refused_before_identity_consumes_chunks() {
        let consumed = std::cell::Cell::new(0usize);
        let chunks = std::iter::once_with(|| {
            consumed.set(consumed.get() + 1);
            &[][..]
        });
        assert_eq!(
            rgba_identity(2, 2, TextureEncoding::Srgb, 4, chunks),
            Err(TextureError::RgbaLength {
                expected: 16,
                got: 4,
            })
        );
        assert_eq!(consumed.get(), 0);
    }

    #[test]
    fn texel_capacity_overflow_is_a_typed_allocation_refusal() {
        let pixels = u64::try_from(usize::MAX).unwrap_or(u64::MAX);
        assert_eq!(
            allocate_texels(usize::MAX),
            Err(TextureError::AllocationFailed { pixels })
        );
    }

    #[test]
    fn native_decode_uses_fmn_codec_and_keeps_output_orientation() {
        let png = include_bytes!("../../fmn-codec/tests/fixtures/png/rgba8.png");
        let texture =
            Texture::decode("asset.PNG", png, TextureLimits::default()).expect("native PNG decode");
        assert_eq!(texture.orientation(), TextureOrientation::TopLeft);
        assert!(matches!(
            texture.source(),
            TextureSource::PngAssumedSrgb | TextureSource::PngSrgb(_) | TextureSource::PngGamma(_)
        ));

        let jpeg = include_bytes!("../../fmn-codec/tests/fixtures/jpeg/orient6_le.jpg");
        let oriented = Texture::decode("portrait.jpeg", jpeg, TextureLimits::default())
            .expect("native JPEG decode");
        assert!(matches!(
            oriented.source(),
            TextureSource::Jpeg { orientation: 6, .. }
        ));
        assert!(oriented.width() > 0 && oriented.height() > 0);
    }

    #[test]
    fn exotic_formats_name_the_optional_capability_and_alternative() {
        let error = Texture::decode("photo.webp", b"RIFF....WEBP", TextureLimits::default())
            .expect_err("webp is not native");
        assert_eq!(
            error,
            TextureError::RequiresFfmpeg {
                format: "webp".to_owned()
            }
        );
        let text = error.to_string();
        assert!(text.contains("ffmpeg"));
        assert!(text.contains("PNG/JPEG"));
    }

    #[test]
    fn v_zero_is_the_top_row_and_bilinear_centres_are_exact() {
        let texture = matrix();
        let red = texture.sample([0.25, 0.25], policy(TextureWrap::ClampToEdge));
        let blue = texture.sample([0.25, 0.75], policy(TextureWrap::ClampToEdge));
        assert!(close(red.r, 1.0) && close(red.g, 0.0) && close(red.b, 0.0));
        assert!(close(blue.r, 0.0) && close(blue.g, 0.0) && close(blue.b, 1.0));
    }

    #[test]
    fn wrap_policy_matrix_is_explicit() {
        let texture = matrix();
        let repeated = texture.sample([1.25, 0.25], policy(TextureWrap::Repeat));
        assert!(close(repeated.r, 1.0) && close(repeated.g, 0.0));

        let clamped = texture.sample([1.25, 0.25], policy(TextureWrap::ClampToEdge));
        assert!(close(clamped.r, 0.0) && close(clamped.g, 1.0));

        let mirrored = texture.sample([1.25, 0.25], policy(TextureWrap::MirroredRepeat));
        assert!(close(mirrored.r, 0.0) && close(mirrored.g, 1.0));
    }

    #[test]
    fn extreme_finite_uvs_preserve_wrap_phase_and_finite_colours() {
        let red = [1.0, 0.0, 0.0, 1.0];
        let green = [0.0, 1.0, 0.0, 1.0];
        let blue = [0.0, 0.0, 1.0, 1.0];
        let white = [1.0; 4];
        let seam = [1.0, 0.5, 0.5, 1.0];
        let first_pair = [0.5, 0.5, 0.0, 1.0];
        let last_pair = [0.5, 0.5, 1.0, 1.0];
        let texture = Texture::from_premultiplied_linear(
            4,
            1,
            [red, green, blue, white]
                .into_iter()
                .map(|colour| colour.map(|value| value as f32))
                .collect(),
        )
        .unwrap();
        let sample = |u, wrap| {
            let colour = texture.sample(
                [u, 0.5],
                SamplerPolicy {
                    wrap_u: wrap,
                    wrap_v: TextureWrap::ClampToEdge,
                },
            );
            [colour.r, colour.g, colour.b, colour.a]
        };
        // Both signs and both multiplication overflow and integer-index
        // saturation. These representable values have even integral phase.
        for magnitude in [f64::MAX, 2.0_f64.powi(63)] {
            for sign in [-1.0, 1.0] {
                let u = sign * magnitude;
                assert_eq!(sample(u, TextureWrap::Repeat), seam);
                assert_eq!(sample(u, TextureWrap::MirroredRepeat), red);
                assert_eq!(
                    sample(u, TextureWrap::ClampToEdge),
                    if sign < 0.0 { red } else { white }
                );
            }
        }
        // An odd integral phase must mirror onto the opposite edge.
        for u in [4_503_599_627_370_497.0, -4_503_599_627_370_497.0] {
            assert_eq!(sample(u, TextureWrap::Repeat), seam);
            assert_eq!(sample(u, TextureWrap::MirroredRepeat), white);
        }
        // Four texels distinguish quarter-period phases that a 2x2 fixture
        // would mask. These products are large but do not overflow.
        let even = 1_125_899_906_842_624.0;
        for (u, repeated, mirrored) in [
            (even + 0.25, first_pair, first_pair),
            (-even - 0.25, last_pair, first_pair),
            (even + 0.75, last_pair, last_pair),
            (-even - 0.75, first_pair, last_pair),
        ] {
            assert_eq!(sample(u, TextureWrap::Repeat), repeated, "{u}");
            assert_eq!(sample(u, TextureWrap::MirroredRepeat), mirrored, "{u}");
        }
        // A non-power-of-two dimension must retain the original UV phase,
        // not the already-rounded product's phase.
        let three = Texture::from_premultiplied_linear(
            3,
            1,
            vec![
                [1.0, 0.0, 0.0, 1.0],
                [0.0, 1.0, 0.0, 1.0],
                [0.0, 0.0, 1.0, 1.0],
            ],
        )
        .unwrap();
        for u in [2_251_799_813_685_248.5, -2_251_799_813_685_248.5] {
            let colour = three.sample([u, 0.5], policy(TextureWrap::Repeat));
            assert_eq!([colour.r, colour.g, colour.b, colour.a], green);
        }
    }

    #[test]
    fn large_uv_axes_wrap_independently_and_nonfinite_inputs_still_refuse() {
        let texture = matrix();
        for (uv, wrap_u, wrap_v, expected) in [
            (
                [f64::MAX, -f64::MAX],
                TextureWrap::ClampToEdge,
                TextureWrap::MirroredRepeat,
                [0.0, 1.0, 0.0, 1.0],
            ),
            (
                [f64::MAX, -f64::MAX],
                TextureWrap::Repeat,
                TextureWrap::ClampToEdge,
                [0.5, 0.5, 0.0, 1.0],
            ),
            (
                [f64::MAX, -4_503_599_627_370_497.0],
                TextureWrap::MirroredRepeat,
                TextureWrap::MirroredRepeat,
                [0.0, 0.0, 1.0, 1.0],
            ),
            (
                [-f64::MAX, f64::MAX],
                TextureWrap::ClampToEdge,
                TextureWrap::Repeat,
                [0.5, 0.0, 0.5, 1.0],
            ),
            (
                [-f64::MAX, f64::MAX],
                TextureWrap::Repeat,
                TextureWrap::Repeat,
                [0.5, 0.5, 0.5, 1.0],
            ),
        ] {
            let colour = texture.sample(uv, SamplerPolicy { wrap_u, wrap_v });
            assert_eq!([colour.r, colour.g, colour.b, colour.a], expected);
        }
        for wrap in [
            TextureWrap::Repeat,
            TextureWrap::MirroredRepeat,
            TextureWrap::ClampToEdge,
        ] {
            for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                for uv in [[invalid, f64::MAX], [f64::MAX, invalid]] {
                    let colour = texture.sample(uv, policy(wrap));
                    assert_eq!([colour.r, colour.g, colour.b, colour.a], [0.0; 4]);
                }
            }
        }
    }

    #[test]
    fn ordinary_uvs_keep_known_premultiplied_colour_bits() {
        use TextureWrap::{ClampToEdge, MirroredRepeat, Repeat};

        let texture = Texture::from_premultiplied_linear(
            2,
            1,
            vec![[0.25, 0.0, 0.0, 0.5], [0.0, 0.0, 0.25, 0.25]],
        )
        .unwrap();
        // Independent exact-colour fixtures: the binary fractions interpolate
        // exactly in f32; unpremultiplication supplies the stated ratios.
        for (u, wrap, expected) in [
            (0.25, Repeat, [0.5, 0.0, 0.0, 0.5]),
            (0.75, Repeat, [0.0, 0.0, 1.0, 0.25]),
            (0.5, Repeat, [1.0 / 3.0, 0.0, 1.0 / 3.0, 3.0 / 8.0]),
            (-0.125, Repeat, [1.0 / 5.0, 0.0, 3.0 / 5.0, 5.0 / 16.0]),
            (0.125, Repeat, [3.0 / 7.0, 0.0, 1.0 / 7.0, 7.0 / 16.0]),
            (1.25, Repeat, [0.5, 0.0, 0.0, 0.5]),
            (1.25, MirroredRepeat, [0.0, 0.0, 1.0, 0.25]),
            (-0.25, MirroredRepeat, [0.5, 0.0, 0.0, 0.5]),
            (1.25, ClampToEdge, [0.0, 0.0, 1.0, 0.25]),
            (-0.25, ClampToEdge, [0.5, 0.0, 0.0, 0.5]),
        ] {
            let colour = texture.sample([u, 0.5], policy(wrap));
            assert_eq!(
                [colour.r, colour.g, colour.b, colour.a].map(f64::to_bits),
                expected.map(f64::to_bits)
            );
        }
    }

    #[test]
    fn image_raster_with_large_repeat_uvs_matches_its_periodic_phase() {
        use crate::{
            Camera, CameraConfig, SurfaceDraw, SurfaceMesh, SurfaceVertex, ThreeDDraw, ThreeDJob,
            Tiling,
        };

        let camera = Camera::new(CameraConfig {
            resolution: (16, 16),
            ..CameraConfig::default()
        })
        .unwrap();
        let texture = matrix();
        let half_width = camera.frame().width() / 2.0;
        let half_height = camera.frame().height() / 2.0;
        let raster = |uv, threads| {
            let mesh = SurfaceMesh::from_uv_grid(
                [
                    [-half_width, half_height, 0.0],
                    [-half_width, -half_height, 0.0],
                    [half_width, half_height, 0.0],
                    [half_width, -half_height, 0.0],
                ]
                .map(|point| SurfaceVertex::textured(point, [0.0, 0.0, 1.0], uv, 1.0))
                .to_vec(),
                (2, 2),
            )
            .unwrap();
            let draws = [ThreeDDraw::Surface(SurfaceDraw::image(&mesh, &texture))];
            ThreeDJob::new(&camera, &draws, Tiling::default())
                .unwrap()
                .render(threads)
                .unwrap()
        };
        let reference = raster([0.0, 0.0], 1);
        let centre = 8 * reference.layout().stride(0) + 8 * 8;
        // The periodic seam averages all four texels to opaque half-grey.
        // A blank or missing draw must not make frame equivalence vacuous.
        assert_eq!(
            &reference.plane(0)[centre..centre + 8],
            &[0x00, 0x38, 0x00, 0x38, 0x00, 0x38, 0x00, 0x3c]
        );
        let huge = 2.0_f64.powi(80);
        for threads in [1, 4] {
            let actual = raster([huge, -huge], threads);
            assert_eq!(actual.plane(0), reference.plane(0));
        }
    }

    #[test]
    fn filtering_is_linear_light_and_premultiplied_alpha() {
        let texture = Texture::from_rgba8(
            2,
            1,
            &[255, 0, 0, 0, 0, 0, 255, 255],
            TextureEncoding::Linear,
        )
        .expect("valid");
        let sample = texture.sample([0.5, 0.5], policy(TextureWrap::ClampToEdge));
        assert!(close(sample.a, 0.5));
        assert!(close(sample.r, 0.0), "transparent red must not bleed");
        assert!(close(sample.b, 1.0));
    }

    #[test]
    fn gamma_and_srgb_decode_before_filtering() {
        let linear =
            Texture::from_rgba8(1, 1, &[128, 128, 128, 255], TextureEncoding::Gamma(100_000))
                .expect("linear gamma");
        let gamma =
            Texture::from_rgba8(1, 1, &[128, 128, 128, 255], TextureEncoding::Gamma(50_000))
                .expect("gamma half");
        let a = linear.texel(0, 0).expect("texel").r;
        let b = gamma.texel(0, 0).expect("texel").r;
        assert!(close(a, 128.0 / 255.0));
        assert!(close(b, (128.0_f64 / 255.0).powi(2)));
    }

    #[test]
    fn dimensions_are_checked_before_allocation() {
        assert!(matches!(
            Texture::from_rgba8(2, 2, &[0; 4], TextureEncoding::Srgb),
            Err(TextureError::RgbaLength {
                expected: 16,
                got: 4
            })
        ));
        assert_eq!(
            Texture::from_rgba8(0, 1, &[], TextureEncoding::Srgb),
            Err(TextureError::InvalidDimensions)
        );
    }
}
