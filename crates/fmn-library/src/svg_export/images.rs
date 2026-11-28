//! Lossless embedded assets, affine placement, and bounded texture borders.

use fmn_codec::{CompressionLevel, PngEncoder};
use fmn_geom::SvgEmbeddedImage;
use fmn_mobject::{Entry, ImageColorSpace, ImageResource, ImageWrap, Mob, Stage};

use super::SvgExportError;

const UV: [[f32; 2]; 6] = [
    [0.0, 0.0],
    [0.0, 1.0],
    [1.0, 0.0],
    [1.0, 1.0],
    [1.0, 0.0],
    [0.0, 1.0],
];

pub(super) struct ImageBudget {
    remaining: usize,
    encoder: PngEncoder,
}

impl ImageBudget {
    pub(super) fn new(max_bytes: usize) -> Self {
        Self {
            remaining: max_bytes,
            encoder: PngEncoder::new(),
        }
    }

    fn charge(&mut self, width: u32, height: u32) -> Result<(usize, usize), SvgExportError> {
        let width = usize::try_from(width).map_err(|_| SvgExportError::ImageLimit)?;
        let height = usize::try_from(height).map_err(|_| SvgExportError::ImageLimit)?;
        let rgba = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .ok_or(SvgExportError::ImageLimit)?;
        let filtered = rgba.checked_add(height).ok_or(SvgExportError::ImageLimit)?;
        // The owned DEFLATE encoder chooses stored blocks whenever those are
        // smaller. Twice the filtered stream plus 1024 bytes conservatively
        // covers their headers, zlib framing and the fixed PNG chunks.
        let png_bound = filtered
            .checked_mul(2)
            .and_then(|n| n.checked_add(1024))
            .ok_or(SvgExportError::ImageLimit)?;
        let emitted = png_bound
            .checked_add(2)
            .map(|n| n / 3)
            .and_then(|n| n.checked_mul(4))
            .and_then(|n| n.checked_add(2048))
            .ok_or(SvgExportError::ImageLimit)?;
        self.remaining = self
            .remaining
            .checked_sub(emitted)
            .ok_or(SvgExportError::ImageLimit)?;
        Ok((rgba, png_bound))
    }
}

fn unsupported(detail: &'static str) -> SvgExportError {
    SvgExportError::Unsupported(detail)
}

fn record<const N: usize>(
    entry: &Entry,
    row: usize,
    name: &str,
) -> Result<[f32; N], SvgExportError> {
    entry
        .buffer
        .read(row, name)
        .and_then(|values| values.try_into().ok())
        .ok_or_else(|| unsupported("invalid image record schema"))
}

pub(super) fn export(
    stage: &Stage,
    mob: Mob,
    pixel_scale: f64,
    budget: &mut ImageBudget,
) -> Result<SvgEmbeddedImage, SvgExportError> {
    let entry = stage
        .get(mob)
        .ok_or_else(|| unsupported("stale image records"))?;
    if entry.buffer.len() != 6 {
        return Err(unsupported("images require the native two-triangle quad"));
    }
    let image = entry
        .image_resource()
        .ok_or_else(|| unsupported("missing image resource"))?;
    if image.dark_image().is_some() {
        return Err(unsupported("light/dark image pairs require lighting"));
    }
    if image.color_space() != ImageColorSpace::Srgb {
        return Err(unsupported("embedded images require sRGB RGBA8 resources"));
    }
    let uniforms = entry.uniforms();
    if uniforms.depth_test
        || uniforms.shading != [0.0; 3]
        || uniforms
            .clip_planes
            .iter()
            .flatten()
            .any(|value| !value.is_finite())
        || uniforms
            .clip_planes
            .iter()
            .any(|plane| plane[..3].iter().any(|value| *value != 0.0))
    {
        return Err(unsupported(
            "image depth tests, lighting and clip planes require Lumen",
        ));
    }
    let [opacity] = record::<1>(entry, 0, "opacity")?;
    if !opacity.is_finite() || !(0.0..=1.0).contains(&opacity) {
        return Err(unsupported(
            "image opacity must be finite and within [0, 1]",
        ));
    }
    for (row, expected_uv) in UV.iter().enumerate() {
        if record::<2>(entry, row, "im_coords")? != *expected_uv {
            return Err(unsupported(
                "image UVs must cover the native unit-square quad",
            ));
        }
        if record::<1>(entry, row, "opacity")? != [opacity] {
            return Err(unsupported("per-vertex image opacity variation"));
        }
        if !record::<3>(entry, row, "point")?
            .iter()
            .all(|value| value.is_finite())
        {
            return Err(unsupported("non-finite image points"));
        }
    }
    let points = stage
        .get_points(mob)
        .ok_or_else(|| unsupported("missing image points"))?;
    if points.len() != 6
        || !points.iter().flatten().all(|value| value.is_finite())
        || !pixel_scale.is_finite()
        || pixel_scale <= 0.0
    {
        return Err(unsupported("invalid image placement or viewport scale"));
    }
    let origin = [points[0][0], -points[0][1]];
    let u = [points[2][0] - origin[0], -points[2][1] - origin[1]];
    let v = [points[1][0] - origin[0], -points[1][1] - origin[1]];
    let magnitude = points.iter().flatten().map(|n| n.abs()).fold(1.0, f64::max);
    // Allow only native f32 record rounding, bounded to 0.05 output pixel
    // (the projection adapter reserves the other half of its 0.1px bound).
    // An authored non-affine quad must not silently become a rectangle.
    let tolerance = (8.0 * f64::from(f32::EPSILON) * magnitude).min(0.05 / pixel_scale);
    for (point, [s, t]) in points.iter().zip(UV) {
        let expected = [
            origin[0] + f64::from(s) * u[0] + f64::from(t) * v[0],
            origin[1] + f64::from(s) * u[1] + f64::from(t) * v[1],
        ];
        if (point[0] - expected[0]).hypot(-point[1] - expected[1]) > tolerance {
            return Err(unsupported("non-affine image quads require Lumen"));
        }
    }
    let transform = [u[0], u[1], v[0], v[1], origin[0], origin[1]];
    if !transform.iter().all(|n| n.is_finite()) {
        return Err(unsupported("image affine transform exceeds numeric range"));
    }

    let width = image
        .width()
        .checked_add(2)
        .ok_or(SvgExportError::ImageLimit)?;
    let height = image
        .height()
        .checked_add(2)
        .ok_or(SvgExportError::ImageLimit)?;
    let (rgba_len, png_bound) = budget.charge(width, height)?;
    let rgba = padded_pixels(image, rgba_len)?;
    let png = budget
        .encoder
        .encode_rgba8(width, height, &rgba, CompressionLevel::Default);
    if png.len() > png_bound {
        return Err(SvgExportError::ImageLimit);
    }
    let border_u = 1.0 / f64::from(image.width());
    let border_v = 1.0 / f64::from(image.height());
    Ok(SvgEmbeddedImage {
        png,
        transform,
        opacity: f64::from(opacity),
        bounds: [
            -border_u,
            -border_v,
            1.0 + 2.0 * border_u,
            1.0 + 2.0 * border_v,
        ],
    })
}

fn padded_pixels(image: &ImageResource, len: usize) -> Result<Vec<u8>, SvgExportError> {
    let width = image.width() as usize;
    let height = image.height() as usize;
    let mut pixels = Vec::new();
    pixels.try_reserve_exact(len)?;
    let sampler = image.sampler();
    for y in 0..height + 2 {
        let source_y = border_index(y, height, sampler.wrap_v);
        for x in 0..width + 2 {
            let source_x = border_index(x, width, sampler.wrap_u);
            let offset = (source_y * width + source_x) * 4;
            pixels.extend_from_slice(&image.pixels()[offset..offset + 4]);
        }
    }
    Ok(pixels)
}

fn border_index(index: usize, size: usize, wrap: ImageWrap) -> usize {
    if index == 0 {
        if wrap == ImageWrap::Repeat {
            size - 1
        } else {
            0
        }
    } else if index == size + 1 {
        if wrap == ImageWrap::Repeat {
            0
        } else {
            size - 1
        }
    } else {
        index - 1
    }
}

#[cfg(test)]
mod tests;
