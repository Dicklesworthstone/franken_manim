//! Owned YUV4MPEG2 (y4m) container (§14.2) — the native, no-ffmpeg
//! uncompressed video output and the certified raw-frame stream's
//! container option.
//!
//! y4m is a header line plus `FRAME` records of planar YUV data. The
//! writer emits planar I420 (from fmn-frame NV12 buffers, chroma
//! deinterleaved) in the two 4:2:0 chroma sitings `Y4mColorspace`
//! defines; full-resolution C444 output is future work. The exact
//! rational frame rate travels verbatim in the `F` parameter — no
//! float ever touches the timing. A reader lives here too, primarily
//! as the conformance oracle for the writer.

use fmn_frame::{FrameBuffer, PixelFormat};

/// Typed refusals of the y4m codec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Y4mError {
    /// Not a YUV4MPEG2 stream.
    NotY4m,
    /// The stream ended mid-structure.
    Truncated,
    /// A malformed header or frame parameter.
    BadHeader(&'static str),
    /// The declared format cannot be represented by this 8-bit planar reader.
    Unsupported(&'static str),
    /// A declared resource ceiling was exceeded before allocation.
    LimitExceeded {
        /// Name of the bounded resource.
        resource: &'static str,
        /// Inclusive ceiling supplied by the caller.
        limit: u64,
        /// Requested amount, saturated on arithmetic overflow.
        requested: u64,
    },
    /// Frame geometry or cumulative payload cannot fit this address space.
    SizeOverflow,
    /// The allocator refused a checked reservation.
    AllocationFailed,
    /// The writer requires an NV12 source buffer for C420 output.
    WrongSource {
        /// The format that was supplied.
        got: PixelFormat,
    },
    /// Frame geometry does not match the stream header.
    GeometryMismatch,
}

impl std::fmt::Display for Y4mError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotY4m => write!(f, "not a YUV4MPEG2 stream"),
            Self::Truncated => write!(f, "y4m stream truncated"),
            Self::BadHeader(what) => write!(f, "malformed y4m header: {what}"),
            Self::Unsupported(what) => write!(f, "unsupported y4m format: {what}"),
            Self::LimitExceeded {
                resource,
                limit,
                requested,
            } => write!(
                f,
                "y4m {resource} needs {requested}, exceeding the limit {limit}"
            ),
            Self::SizeOverflow => write!(f, "y4m geometry or payload size overflows"),
            Self::AllocationFailed => write!(f, "y4m buffer allocation failed"),
            Self::WrongSource { got } => {
                write!(f, "y4m C420 writer needs an Nv12 source, got {got:?}")
            }
            Self::GeometryMismatch => write!(f, "frame geometry differs from stream header"),
        }
    }
}

impl std::error::Error for Y4mError {}

/// The colorspaces the writer emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Y4mColorspace {
    /// 4:2:0 with MPEG-2 (left-sited) chroma — the ordinary video form.
    C420Mpeg2,
    /// 4:2:0 with JPEG (center-sited) chroma.
    C420Jpeg,
}

impl Y4mColorspace {
    const fn tag(self) -> &'static str {
        match self {
            Self::C420Mpeg2 => "C420mpeg2",
            Self::C420Jpeg => "C420jpeg",
        }
    }
}

/// Encode the complete y4m stream header for an NV12-backed stream.
///
/// # Errors
/// Zero or odd dimensions, a zero frame-rate component, or overflowing geometry.
pub fn y4m_header(
    width: u32,
    height: u32,
    fps: (u32, u32),
    colorspace: Y4mColorspace,
) -> Result<Vec<u8>, Y4mError> {
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(Y4mError::BadHeader("NV12 output needs even dimensions"));
    }
    frame_size(width, height)?;
    if fps.0 == 0 || fps.1 == 0 {
        return Err(Y4mError::BadHeader("frame rate must be positive"));
    }
    Ok(format!(
        "YUV4MPEG2 W{width} H{height} F{}:{} Ip A1:1 {}\n",
        fps.0,
        fps.1,
        colorspace.tag()
    )
    .into_bytes())
}

/// Append one NV12 frame record to a reusable buffer.
///
/// The caller may clear and reuse `out` for each frame, keeping memory
/// duration-independent. Stride padding is dropped and NV12 chroma is
/// deinterleaved into y4m's planar I420 order.
///
/// # Errors
/// [`Y4mError::WrongSource`] / [`Y4mError::GeometryMismatch`].
pub fn append_y4m_frame_nv12(
    out: &mut Vec<u8>,
    width: u32,
    height: u32,
    frame: &FrameBuffer,
) -> Result<(), Y4mError> {
    let layout = frame.layout();
    if layout.format() != PixelFormat::Nv12 {
        return Err(Y4mError::WrongSource {
            got: layout.format(),
        });
    }
    if layout.width() != width || layout.height() != height {
        return Err(Y4mError::GeometryMismatch);
    }
    let payload_bytes = frame_size(width, height)?;
    out.try_reserve(payload_bytes.checked_add(6).ok_or(Y4mError::SizeOverflow)?)
        .map_err(|_| Y4mError::AllocationFailed)?;
    let width = width as usize;
    let height = height as usize;
    out.extend_from_slice(b"FRAME\n");
    let luma = frame.plane(0);
    let luma_stride = layout.stride(0);
    for row in 0..height {
        out.extend_from_slice(&luma[row * luma_stride..row * luma_stride + width]);
    }
    let chroma = frame.plane(1);
    let chroma_stride = layout.stride(1);
    for row in 0..height / 2 {
        let row = &chroma[row * chroma_stride..row * chroma_stride + width];
        for pair in row.as_chunks::<2>().0 {
            out.push(pair[0]);
        }
    }
    for row in 0..height / 2 {
        let row = &chroma[row * chroma_stride..row * chroma_stride + width];
        for pair in row.as_chunks::<2>().0 {
            out.push(pair[1]);
        }
    }
    Ok(())
}

/// A y4m stream writer accumulating into bytes.
#[derive(Debug)]
pub struct Y4mWriter {
    width: u32,
    height: u32,
    out: Vec<u8>,
}

impl Y4mWriter {
    /// Begin a stream: the header carries the exact rational rate.
    ///
    /// # Errors
    /// The same geometry and frame-rate refusals as [`y4m_header`].
    pub fn new(
        width: u32,
        height: u32,
        fps: (u32, u32),
        colorspace: Y4mColorspace,
    ) -> Result<Self, Y4mError> {
        let out = y4m_header(width, height, fps, colorspace)?;
        Ok(Self { width, height, out })
    }

    /// Append one frame from an NV12 buffer (chroma deinterleaved to
    /// the planar I420 layout y4m requires). Stride padding is dropped;
    /// only payload bytes reach the stream.
    ///
    /// # Errors
    /// [`Y4mError::WrongSource`] / [`Y4mError::GeometryMismatch`].
    pub fn write_frame_nv12(&mut self, frame: &FrameBuffer) -> Result<(), Y4mError> {
        append_y4m_frame_nv12(&mut self.out, self.width, self.height, frame)
    }

    /// Finish the stream.
    #[must_use]
    pub fn finish(self) -> Vec<u8> {
        self.out
    }
}

/// A parsed y4m stream (the writer's conformance oracle).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedY4m {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The exact rational rate from the `F` parameter.
    pub fps: (u32, u32),
    /// The colorspace tag, verbatim.
    pub colorspace: String,
    /// Each frame's planar payload (Y, then Cb, then Cr).
    pub frames: Vec<Vec<u8>>,
}

/// Resource ceilings for reading an owned y4m stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Y4mLimits {
    /// Maximum luma pixels in a frame, checked before calculating its payload.
    pub max_pixels: u64,
    /// Maximum frame payloads retained in the result.
    pub max_frames: u64,
    /// Maximum sum of decoded planar payload bytes. Frame-table metadata is
    /// separately bounded by `max_frames`.
    pub max_decoded_bytes: u64,
    /// Maximum bytes before the newline in either kind of header.
    pub max_header_bytes: usize,
}

impl Default for Y4mLimits {
    fn default() -> Self {
        Self {
            max_pixels: 1 << 28,
            max_frames: 1 << 20,
            max_decoded_bytes: 1 << 30,
            max_header_bytes: 4096,
        }
    }
}

fn check_limit(resource: &'static str, requested: u64, limit: u64) -> Result<(), Y4mError> {
    if requested > limit {
        Err(Y4mError::LimitExceeded {
            resource,
            limit,
            requested,
        })
    } else {
        Ok(())
    }
}

fn frame_size(width: u32, height: u32) -> Result<usize, Y4mError> {
    if width == 0 || height == 0 {
        return Err(Y4mError::BadHeader("dimensions must be positive"));
    }
    // A subsampled plane has ceil(width / 2) by ceil(height / 2) samples.
    // Odd-sized external streams are valid and must not lose their last
    // chroma column or row. The NV12-backed writer admits only even sizes.
    let luma = u64::from(width) * u64::from(height);
    let chroma = u64::from(width.div_ceil(2)) * u64::from(height.div_ceil(2));
    let bytes = chroma
        .checked_mul(2)
        .and_then(|chroma| luma.checked_add(chroma))
        .ok_or(Y4mError::SizeOverflow)?;
    usize::try_from(bytes).map_err(|_| Y4mError::SizeOverflow)
}

fn header_line(data: &[u8], max_bytes: usize) -> Result<(&str, &[u8]), Y4mError> {
    let end = data
        .iter()
        .take(max_bytes.saturating_add(1))
        .position(|&byte| byte == b'\n');
    let Some(end) = end else {
        return if data.len() > max_bytes {
            Err(Y4mError::LimitExceeded {
                resource: "header bytes",
                limit: u64::try_from(max_bytes).unwrap_or(u64::MAX),
                requested: u64::try_from(max_bytes.saturating_add(1)).unwrap_or(u64::MAX),
            })
        } else {
            Err(Y4mError::Truncated)
        };
    };
    // YUV4MPEG2 headers are printable ASCII. Validate before byte indexing
    // any tag, so malformed UTF-8 and multibyte tags can never panic.
    if !data[..end].iter().all(|byte| (b' '..=b'~').contains(byte)) {
        return Err(Y4mError::BadHeader("header must be printable ASCII"));
    }
    let line = std::str::from_utf8(&data[..end])
        .map_err(|_| Y4mError::BadHeader("header must be printable ASCII"))?;
    Ok((line, &data[end + 1..]))
}

fn integer(value: &str, field: &'static str) -> Result<u32, Y4mError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Y4mError::BadHeader(field));
    }
    value.parse().map_err(|_| Y4mError::BadHeader(field))
}

fn ratio(value: &str, field: &'static str) -> Result<(u32, u32), Y4mError> {
    let (num, den) = value.split_once(':').ok_or(Y4mError::BadHeader(field))?;
    Ok((integer(num, field)?, integer(den, field)?))
}

fn tag(param: &str) -> Result<(u8, &str), Y4mError> {
    // header_line already established ASCII; a tag also needs a value.
    if param.len() < 2 {
        return Err(Y4mError::BadHeader("empty tag or value"));
    }
    Ok((param.as_bytes()[0], &param[1..]))
}

fn unique(seen: &mut bool, field: &'static str) -> Result<(), Y4mError> {
    if *seen {
        return Err(Y4mError::BadHeader(field));
    }
    *seen = true;
    Ok(())
}

/// Parse an 8-bit progressive 4:2:0 stream using [`Y4mLimits::default`].
///
/// Plane bytes are returned unchanged; the `C420`, `C420jpeg` and `C420mpeg2`
/// tags retain their distinct sampling meanings in [`DecodedY4m::colorspace`].
/// No chroma resampling or color conversion is implied. Missing `C` means
/// `C420` (JPEG siting). Other pixel layouts and interlaced video are refused.
///
/// # Errors
/// Malformed/truncated data, unsupported formats, or resource limits.
pub fn decode_y4m(data: &[u8]) -> Result<DecodedY4m, Y4mError> {
    decode_y4m_with_limits(data, &Y4mLimits::default())
}

/// Parse with explicit header, geometry, frame-count and payload budgets.
///
/// All headers and payload extents are checked before copying. Unknown ASCII
/// extension tags do not change the byte layout; recognized layout/timing
/// tags may occur only once. An empty, fully specified stream is valid.
///
/// # Errors
/// Every refusal in [`Y4mError`].
pub fn decode_y4m_with_limits(data: &[u8], limits: &Y4mLimits) -> Result<DecodedY4m, Y4mError> {
    let (header, mut remaining) = header_line(data, limits.max_header_bytes)?;
    let mut parts = header.split_ascii_whitespace();
    if parts.next() != Some("YUV4MPEG2") {
        return Err(Y4mError::NotY4m);
    }
    let mut width = 0u32;
    let mut height = 0u32;
    let mut fps = (0u32, 0u32);
    let mut colorspace = "C420";
    let mut seen = [false; 6];
    for param in parts {
        let (key, value) = tag(param)?;
        match key {
            b'W' => {
                unique(&mut seen[0], "duplicate W")?;
                width = integer(value, "W")?;
            }
            b'H' => {
                unique(&mut seen[1], "duplicate H")?;
                height = integer(value, "H")?;
            }
            b'F' => {
                unique(&mut seen[2], "duplicate F")?;
                fps = ratio(value, "F")?;
            }
            b'C' => {
                unique(&mut seen[3], "duplicate C")?;
                if !matches!(value, "420" | "420jpeg" | "420mpeg2") {
                    return Err(Y4mError::Unsupported(
                        "expected C420, C420jpeg or C420mpeg2",
                    ));
                }
                colorspace = param;
            }
            b'I' => {
                unique(&mut seen[4], "duplicate I")?;
                match value {
                    "p" => {}
                    "t" | "b" | "m" | "?" => {
                        return Err(Y4mError::Unsupported("only progressive video is supported"));
                    }
                    _ => return Err(Y4mError::BadHeader("I")),
                }
            }
            b'A' => {
                unique(&mut seen[5], "duplicate A")?;
                let aspect = ratio(value, "A")?;
                if aspect != (0, 0) && (aspect.0 == 0 || aspect.1 == 0) {
                    return Err(Y4mError::BadHeader("A"));
                }
            }
            _ => {}
        }
    }
    if width == 0 || height == 0 || fps.0 == 0 || fps.1 == 0 {
        return Err(Y4mError::BadHeader("missing W/H/F"));
    }
    check_limit(
        "pixels",
        u64::from(width) * u64::from(height),
        limits.max_pixels,
    )?;
    let frame_bytes = frame_size(width, height)?;

    let mut frames = Vec::new();
    let mut decoded_bytes = 0_u64;
    while !remaining.is_empty() {
        let (header, payload) = header_line(remaining, limits.max_header_bytes)?;
        let mut fields = header.split_ascii_whitespace();
        if fields.next() != Some("FRAME") {
            return Err(Y4mError::BadHeader("expected FRAME"));
        }
        for field in fields {
            let (key, _) = tag(field)?;
            if key == b'I' {
                return Err(Y4mError::Unsupported("per-frame interlace parameters"));
            }
        }
        let frame_count = u64::try_from(frames.len())
            .ok()
            .and_then(|count| count.checked_add(1))
            .ok_or(Y4mError::SizeOverflow)?;
        check_limit("frames", frame_count, limits.max_frames)?;
        decoded_bytes = decoded_bytes
            .checked_add(u64::try_from(frame_bytes).map_err(|_| Y4mError::SizeOverflow)?)
            .ok_or(Y4mError::SizeOverflow)?;
        check_limit("decoded bytes", decoded_bytes, limits.max_decoded_bytes)?;
        let frame = payload.get(..frame_bytes).ok_or(Y4mError::Truncated)?;
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(frame_bytes)
            .map_err(|_| Y4mError::AllocationFailed)?;
        frames
            .try_reserve(1)
            .map_err(|_| Y4mError::AllocationFailed)?;
        owned.extend_from_slice(frame);
        frames.push(owned);
        remaining = &payload[frame_bytes..];
    }
    Ok(DecodedY4m {
        width,
        height,
        fps,
        colorspace: colorspace.to_string(),
        frames,
    })
}
