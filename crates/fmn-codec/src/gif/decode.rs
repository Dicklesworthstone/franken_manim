//! Native first-raster GIF87a/89a decoding. The logical screen is returned
//! in display order, with untouched pixels transparent when the first image
//! has transparency or there is no global background color.

use std::fmt;

/// Decoded first raster on its logical screen, top row first, assumed sRGB.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedGif {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// A framing, dictionary or configured resource-limit refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GifDecodeError {
    Truncated,
    Invalid(&'static str),
    PixelLimit,
    InputLimit,
    Allocation,
}

impl fmt::Display for GifDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated GIF"),
            Self::Invalid(reason) => write!(f, "invalid GIF: {reason}"),
            Self::PixelLimit => f.write_str("GIF exceeds decoded pixel limit"),
            Self::InputLimit => f.write_str("GIF exceeds encoded byte limit"),
            Self::Allocation => f.write_str("GIF raster allocation failed"),
        }
    }
}
impl std::error::Error for GifDecodeError {}

type Result<T> = std::result::Result<T, GifDecodeError>;

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (bytes, rest) = self
            .0
            .split_at_checked(n)
            .ok_or(GifDecodeError::Truncated)?;
        self.0 = rest;
        Ok(bytes)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn word(&mut self) -> Result<usize> {
        let b = self.take(2)?;
        Ok(usize::from(u16::from_le_bytes([b[0], b[1]])))
    }

    fn palette(&mut self, flags: u8) -> Result<Option<&'a [[u8; 3]]>> {
        if flags & 0x80 == 0 {
            return Ok(None);
        }
        let count = 2usize << (flags & 7);
        Ok(Some(self.take(3 * count)?.as_chunks::<3>().0))
    }

    fn block(&mut self) -> Result<&'a [u8]> {
        let length = self.byte()?;
        self.take(usize::from(length))
    }

    fn skip_blocks(&mut self) -> Result<()> {
        while !self.block()?.is_empty() {}
        Ok(())
    }
}

struct Codes<'a, 'b> {
    input: &'b mut Input<'a>,
    block: &'a [u8],
    bits: u32,
    count: u8,
}

impl Codes<'_, '_> {
    fn read(&mut self, width: u8) -> Result<usize> {
        while self.count < width {
            if self.block.is_empty() {
                self.block = self.input.block()?;
            }
            let (&next, rest) = self.block.split_first().ok_or(GifDecodeError::Invalid(
                "image data ended before LZW end code",
            ))?;
            self.block = rest;
            self.bits |= u32::from(next) << self.count;
            self.count += 8;
        }
        let code = (self.bits & ((1 << width) - 1)) as usize;
        self.bits >>= width;
        self.count -= width;
        Ok(code)
    }
}

fn indices(input: &mut Input<'_>, count: usize) -> Result<Vec<u8>> {
    let minimum = input.byte()?;
    if !(2..=8).contains(&minimum) {
        return Err(GifDecodeError::Invalid("LZW minimum code size"));
    }
    let clear = 1usize << minimum;
    let end = clear + 1;
    let mut codes = Codes {
        input,
        block: &[],
        bits: 0,
        count: 0,
    };
    let mut width = minimum + 1;
    let mut next = end + 1;
    let mut previous = None;
    let mut prefix = [0_u16; 4096];
    let mut suffix = [0_u8; 4096];
    let mut stack = [0_u8; 4096];
    let mut out = Vec::new();
    out.try_reserve_exact(count)
        .map_err(|_| GifDecodeError::Allocation)?;
    loop {
        let code = codes.read(width)?;
        if code == clear {
            next = end + 1;
            width = minimum + 1;
            previous = None;
            continue;
        }
        if code == end {
            if out.len() != count {
                return Err(GifDecodeError::Invalid("image pixel count"));
            }
            codes.input.skip_blocks()?;
            return Ok(out);
        }
        if code > next || (code == next && previous.is_none()) {
            return Err(GifDecodeError::Invalid("undefined LZW code"));
        }
        // A reference to the next entry denotes the preceding string
        // followed by its own first byte (the GIF LZW KwKwK case).
        let mut entry = if code == next {
            previous.ok_or(GifDecodeError::Invalid("missing LZW prefix"))?
        } else {
            code
        };
        let mut length = 0;
        while entry > end {
            stack[length] = suffix[entry];
            length += 1;
            entry = usize::from(prefix[entry]);
        }
        let first = entry as u8;
        let expansion = length + 1 + usize::from(code == next);
        if expansion > count - out.len() {
            return Err(GifDecodeError::Invalid(
                "image data exceeds frame dimensions",
            ));
        }
        out.push(first);
        out.extend(stack[..length].iter().rev().copied());
        if code == next {
            out.push(first);
        }
        if let Some(old) = previous
            && next < 4096
        {
            prefix[next] = old as u16;
            suffix[next] = first;
            next += 1;
            if next == 1 << width && width < 12 {
                width += 1;
            }
        }
        previous = Some(code);
    }
}

/// Decode the first image, honoring its palette, placement, transparency and
/// four-pass interlacing. Later frames and their disposal are outside this still.
///
/// # Errors
/// Refuses malformed framing, invalid color indices, invalid LZW codes and
/// images exceeding the explicit input-byte or logical-screen pixel budget.
pub fn decode_gif(bytes: &[u8], max_input_bytes: u64, max_pixels: u64) -> Result<DecodedGif> {
    if bytes.len() as u64 > max_input_bytes {
        return Err(GifDecodeError::InputLimit);
    }
    let mut input = Input(bytes);
    if !matches!(input.take(6)?, b"GIF87a" | b"GIF89a") {
        return Err(GifDecodeError::Invalid("signature"));
    }
    let width = input.word()?;
    let height = input.word()?;
    let pixels = width * height;
    if pixels == 0 {
        return Err(GifDecodeError::Invalid("empty logical screen"));
    }
    if pixels as u64 > max_pixels {
        return Err(GifDecodeError::PixelLimit);
    }
    let header = input.take(3)?;
    let global = input.palette(header[0])?;
    let mut transparent = None;
    loop {
        match input.byte()? {
            0x21 => {
                match input.byte()? {
                    0xf9 => {
                        let gce = input.block()?;
                        if gce.len() != 4 || input.byte()? != 0 {
                            return Err(GifDecodeError::Invalid("graphic control extension"));
                        }
                        transparent = (gce[0] & 1 != 0).then_some(gce[3]);
                    }
                    label => {
                        // GIF89a §12 classifies even unrecognized extensions by
                        // label. A graphic-rendering block consumes the pending
                        // GCE. Control and special-purpose blocks preserve it.
                        if label <= 0x7f && label != 0x3b {
                            transparent = None;
                        }
                        input.skip_blocks()?;
                    }
                }
            }
            0x2c => break,
            0x3b => return Err(GifDecodeError::Invalid("no raster image")),
            _ => return Err(GifDecodeError::Invalid("unknown block type")),
        }
    }
    let left = input.word()?;
    let top = input.word()?;
    let w = input.word()?;
    let h = input.word()?;
    if w == 0 || h == 0 || left + w > width || top + h > height {
        return Err(GifDecodeError::Invalid("frame outside logical screen"));
    }
    let flags = input.byte()?;
    let palette = input
        .palette(flags)?
        .or(global)
        .ok_or(GifDecodeError::Invalid("missing color table"))?;
    let source = indices(&mut input, w * h)?;
    let mut rgba = Vec::new();
    let len = pixels.checked_mul(4).ok_or(GifDecodeError::PixelLimit)?;
    rgba.try_reserve_exact(len)
        .map_err(|_| GifDecodeError::Allocation)?;
    rgba.resize(len, 0);
    if transparent.is_none()
        && (w != width || h != height)
        && let Some(colors) = global
    {
        let &[r, g, b] = colors
            .get(usize::from(header[1]))
            .ok_or(GifDecodeError::Invalid("background color index"))?;
        for pixel in rgba.chunks_exact_mut(4) {
            pixel.copy_from_slice(&[r, g, b, 255]);
        }
    }
    let passes: &[(usize, usize)] = if flags & 0x40 != 0 {
        &[(0, 8), (4, 8), (2, 4), (1, 2)]
    } else {
        &[(0, 1)]
    };
    let rows = passes
        .iter()
        .flat_map(|&(start, step)| (start..h).step_by(step));
    for (y, row) in rows.zip(source.chunks_exact(w)) {
        let start = ((top + y) * width + left) * 4;
        for (pixel, &index) in rgba[start..start + 4 * w].chunks_exact_mut(4).zip(row) {
            if transparent != Some(index) {
                let &[r, g, b] = palette
                    .get(usize::from(index))
                    .ok_or(GifDecodeError::Invalid("palette index"))?;
                pixel.copy_from_slice(&[r, g, b, 255]);
            }
        }
    }
    Ok(DecodedGif {
        width: width as u32,
        height: height as u32,
        rgba,
    })
}
