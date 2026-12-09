//! Native still and animated GIF87a/89a decoding. The logical screen is returned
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
    FrameLimit,
    Allocation,
}

impl fmt::Display for GifDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated GIF"),
            Self::Invalid(reason) => write!(f, "invalid GIF: {reason}"),
            Self::PixelLimit => f.write_str("GIF exceeds decoded pixel limit"),
            Self::InputLimit => f.write_str("GIF exceeds encoded byte limit"),
            Self::FrameLimit => f.write_str("GIF exceeds frame count limit"),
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

/// A complete display frame after transparency and disposal have been applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GifFrame {
    /// Delay from the graphic control extension, in hundredths of a second.
    pub delay_cs: u16,
    /// Logical-screen-sized, top-down sRGB RGBA pixels.
    pub rgba: Vec<u8>,
}

/// A decoded sequence. A missing loop extension specifies one play. Zero
/// specifies indefinite repetition; any other value counts additional plays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GifAnimation {
    pub width: u32,
    pub height: u32,
    pub repeat_count: Option<u16>,
    pub frames: Vec<GifFrame>,
}

#[derive(Default)]
struct Control {
    transparent: Option<u8>,
    delay_cs: u16,
    disposal: u8,
}

struct Decoder<'a> {
    input: Input<'a>,
    width: usize,
    height: usize,
    background: usize,
    palette: Option<&'a [[u8; 3]]>,
    repeat_count: Option<u16>,
}

impl<'a> Decoder<'a> {
    fn open(bytes: &'a [u8], max_input_bytes: u64, max_pixels: u64) -> Result<Self> {
        if bytes.len() as u64 > max_input_bytes {
            return Err(GifDecodeError::InputLimit);
        }
        let mut input = Input(bytes);
        if !matches!(input.take(6)?, b"GIF87a" | b"GIF89a") {
            return Err(GifDecodeError::Invalid("signature"));
        }
        let width = input.word()?;
        let height = input.word()?;
        if width * height == 0 {
            return Err(GifDecodeError::Invalid("empty logical screen"));
        }
        if (width * height) as u64 > max_pixels {
            return Err(GifDecodeError::PixelLimit);
        }
        let header = input.take(3)?;
        let palette = input.palette(header[0])?;
        Ok(Self {
            input,
            width,
            height,
            background: usize::from(header[1]),
            palette,
            repeat_count: None,
        })
    }

    fn next_image(&mut self, animation: bool) -> Result<Option<Control>> {
        let mut control = Control::default();
        loop {
            match self.input.byte()? {
                0x2c => return Ok(Some(control)),
                0x3b => return Ok(None),
                0x21 => match self.input.byte()? {
                    0xf9 => {
                        let gce = self.input.block()?;
                        if gce.len() != 4 || self.input.byte()? != 0 {
                            return Err(GifDecodeError::Invalid("graphic control extension"));
                        }
                        control = Control {
                            transparent: (gce[0] & 1 != 0).then_some(gce[3]),
                            delay_cs: u16::from_le_bytes([gce[1], gce[2]]),
                            disposal: (gce[0] >> 2) & 7,
                        };
                    }
                    0xff if animation => {
                        let app = self.input.block()?;
                        if app.is_empty() {
                            continue;
                        }
                        if matches!(app, b"NETSCAPE2.0" | b"ANIMEXTS1.0") {
                            let data = self.input.block()?;
                            let [1, low, high] = *data else {
                                return Err(GifDecodeError::Invalid("animation loop extension"));
                            };
                            self.repeat_count = Some(u16::from_le_bytes([low, high]));
                        }
                        self.input.skip_blocks()?;
                    }
                    label => {
                        // Graphic-rendering extensions consume a pending GCE.
                        if label <= 0x7f && label != 0x3b {
                            control = Control::default();
                        }
                        self.input.skip_blocks()?;
                    }
                },
                _ => return Err(GifDecodeError::Invalid("unknown block type")),
            }
        }
    }

    fn background_color(&self, transparent: Option<u8>) -> Result<[u8; 4]> {
        if transparent.is_none()
            && let Some(palette) = self.palette
        {
            let &[r, g, b] = palette
                .get(self.background)
                .ok_or(GifDecodeError::Invalid("background color index"))?;
            return Ok([r, g, b, 255]);
        }
        Ok([0; 4])
    }

    /// Draw onto a separate display buffer. For restore-previous the caller
    /// keeps its original canvas; no history of earlier restore areas is needed.
    fn draw(&mut self, previous: &[u8], control: &Control) -> Result<(Vec<u8>, Rect)> {
        let rect = Rect {
            left: self.input.word()?,
            top: self.input.word()?,
            width: self.input.word()?,
            height: self.input.word()?,
        };
        if rect.width == 0
            || rect.height == 0
            || rect.left + rect.width > self.width
            || rect.top + rect.height > self.height
        {
            return Err(GifDecodeError::Invalid("frame outside logical screen"));
        }
        let flags = self.input.byte()?;
        let palette = self
            .input
            .palette(flags)?
            .or(self.palette)
            .ok_or(GifDecodeError::Invalid("missing color table"))?;
        let source = indices(&mut self.input, rect.width * rect.height)?;
        let len = (self.width * self.height)
            .checked_mul(4)
            .ok_or(GifDecodeError::PixelLimit)?;
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(len)
            .map_err(|_| GifDecodeError::Allocation)?;
        if previous.is_empty() {
            rgba.resize(len, 0);
            if rect.width != self.width || rect.height != self.height {
                let background = self.background_color(control.transparent)?;
                for pixel in rgba.chunks_exact_mut(4) {
                    pixel.copy_from_slice(&background);
                }
            }
        } else {
            rgba.extend_from_slice(previous);
        }
        let passes: &[(usize, usize)] = if flags & 0x40 != 0 {
            &[(0, 8), (4, 8), (2, 4), (1, 2)]
        } else {
            &[(0, 1)]
        };
        let rows = passes
            .iter()
            .flat_map(|&(start, step)| (start..rect.height).step_by(step));
        for (y, row) in rows.zip(source.chunks_exact(rect.width)) {
            let start = ((rect.top + y) * self.width + rect.left) * 4;
            for (pixel, &index) in rgba[start..start + 4 * rect.width]
                .chunks_exact_mut(4)
                .zip(row)
            {
                if control.transparent != Some(index) {
                    let &[r, g, b] = palette
                        .get(usize::from(index))
                        .ok_or(GifDecodeError::Invalid("palette index"))?;
                    pixel.copy_from_slice(&[r, g, b, 255]);
                }
            }
        }
        Ok((rgba, rect))
    }
}

#[derive(Clone, Copy)]
struct Rect {
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

/// Decode the first picture without reading or allocating any later frames.
///
/// # Errors
/// Refuses malformed framing, invalid color indices, invalid LZW codes and
/// images exceeding the explicit input-byte or logical-screen pixel budget.
pub fn decode_gif(bytes: &[u8], max_input_bytes: u64, max_pixels: u64) -> Result<DecodedGif> {
    let mut decoder = Decoder::open(bytes, max_input_bytes, max_pixels)?;
    let control = decoder
        .next_image(false)?
        .ok_or(GifDecodeError::Invalid("no raster image"))?;
    let (rgba, _) = decoder.draw(&[], &control)?;
    Ok(DecodedGif {
        width: decoder.width as u32,
        height: decoder.height as u32,
        rgba,
    })
}

/// Decode all raster frames, including local palettes, transparent overlays,
/// restore-background and restore-previous disposal. Delays are unmodified.
///
/// # Errors
/// Each logical-screen frame counts against both the frame count and
/// cumulative pixel budgets before its LZW data is decoded. An incomplete
/// animation (including a missing trailer) returns no partial sequence.
pub fn decode_gif_animation(
    bytes: &[u8],
    max_input_bytes: u64,
    max_pixels: u64,
    max_frames: usize,
    max_total_pixels: u64,
) -> Result<GifAnimation> {
    let mut decoder = Decoder::open(bytes, max_input_bytes, max_pixels)?;
    let mut frames = Vec::new();
    let mut canvas = Vec::new();
    let pixels = (decoder.width * decoder.height) as u64;
    let mut remaining = max_total_pixels;
    while let Some(control) = decoder.next_image(true)? {
        if frames.len() >= max_frames {
            return Err(GifDecodeError::FrameLimit);
        }
        remaining = remaining
            .checked_sub(pixels)
            .ok_or(GifDecodeError::PixelLimit)?;
        if control.disposal > 3 {
            return Err(GifDecodeError::Invalid("reserved disposal method"));
        }
        let (rgba, rect) = decoder.draw(&canvas, &control)?;
        if canvas.is_empty() {
            canvas
                .try_reserve_exact(rgba.len())
                .map_err(|_| GifDecodeError::Allocation)?;
        }
        match control.disposal {
            3 if canvas.is_empty() => {
                // Before the first frame the entire logical screen is background.
                let background = decoder.background_color(control.transparent)?;
                canvas.resize(rgba.len(), 0);
                for pixel in canvas.chunks_exact_mut(4) {
                    pixel.copy_from_slice(&background);
                }
            }
            3 => {}
            _ => {
                canvas.clear();
                canvas.extend_from_slice(&rgba);
                if control.disposal == 2 {
                    let background = decoder.background_color(control.transparent)?;
                    for y in rect.top..rect.top + rect.height {
                        let start = (y * decoder.width + rect.left) * 4;
                        for pixel in canvas[start..start + rect.width * 4].chunks_exact_mut(4) {
                            pixel.copy_from_slice(&background);
                        }
                    }
                }
            }
        }
        frames
            .try_reserve(1)
            .map_err(|_| GifDecodeError::Allocation)?;
        frames.push(GifFrame {
            delay_cs: control.delay_cs,
            rgba,
        });
    }
    if frames.is_empty() {
        return Err(GifDecodeError::Invalid("no raster image"));
    }
    Ok(GifAnimation {
        width: decoder.width as u32,
        height: decoder.height as u32,
        repeat_count: decoder.repeat_count,
        frames,
    })
}
