//! Project native image triangles without replacing their raster resource.

use fmn_mobject::{Entry, ImageColorSpace, Mob, Stage, StageError};

use super::{GeometryBudget, ProjectedFamily, SvgProjectionError, curves, unsupported};
use crate::Camera;

const UV: [[f32; 2]; 6] = [
    [0.0, 0.0],
    [0.0, 1.0],
    [1.0, 0.0],
    [1.0, 1.0],
    [1.0, 0.0],
    [0.0, 1.0],
];

fn record<const N: usize>(
    entry: &Entry,
    row: usize,
    name: &str,
) -> Result<[f32; N], SvgProjectionError> {
    entry
        .buffer
        .read(row, name)
        .and_then(|values| values.try_into().ok())
        .ok_or_else(|| unsupported("invalid image record schema"))
}

pub(super) fn validate(entry: &Entry) -> Result<(), SvgProjectionError> {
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
    if !entry.uniforms().is_fixed_in_frame.is_finite() {
        return Err(unsupported("invalid image camera attachment"));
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
    Ok(())
}

pub(super) fn project(
    stage: &Stage,
    source: Mob,
    camera: &Camera,
    budget: &mut GeometryBudget,
    projected: &mut Stage,
) -> Result<ProjectedFamily, SvgProjectionError> {
    let points = stage
        .get_points(source)
        .ok_or_else(|| unsupported("stale image points"))?;
    let attachment = stage
        .uniforms(source)
        .ok_or(StageError::StaleHandle)?
        .is_fixed_in_frame;
    let projection = camera.projection();
    let (width, height) = camera.pixel_shape();
    let mut pixels = Vec::new();
    budget.charge(6, 1)?;
    pixels.try_reserve_exact(6)?;
    let mut homogeneous_w = None;
    for point in points {
        let clip = projection.project(point, attachment);
        let [_, _, z, w] = clip.clip;
        if !clip.clip.iter().all(|value| value.is_finite()) {
            return Err(unsupported("invalid image camera projection"));
        }
        if w <= 0.0 || z.abs() > w {
            return Err(unsupported(
                "image quads crossing camera depth or horizon planes",
            ));
        }
        if homogeneous_w.is_some_and(|first| first != w) {
            return Err(unsupported("projective image mapping requires Lumen"));
        }
        homogeneous_w = Some(w);
        let pixel = clip
            .pixel((width, height))
            .ok_or_else(|| unsupported("invalid image projection"))?;
        let exact = [
            pixel[0] - f64::from(width) / 2.0,
            f64::from(height) / 2.0 - pixel[1],
        ];
        let rounded = curves::record(exact)?;
        if (exact[0] - rounded[0]).hypot(exact[1] - rounded[1]) > 0.05 {
            return Err(unsupported("projected image exceeds native SVG precision"));
        }
        pixels.push(rounded);
    }
    let origin = pixels[0];
    let u = [pixels[2][0] - origin[0], pixels[2][1] - origin[1]];
    let v = [pixels[1][0] - origin[0], pixels[1][1] - origin[1]];
    let magnitude = pixels.iter().flatten().map(|n| n.abs()).fold(1.0, f64::max);
    let tolerance = (8.0 * f64::from(f32::EPSILON) * magnitude).min(0.05);
    for (point, [s, t]) in pixels.iter().zip(UV) {
        let expected = [
            origin[0] + f64::from(s) * u[0] + f64::from(t) * v[0],
            origin[1] + f64::from(s) * u[1] + f64::from(t) * v[1],
        ];
        if (point[0] - expected[0]).hypot(point[1] - expected[1]) > tolerance {
            return Err(unsupported("non-affine image quads require Lumen"));
        }
    }
    let target = stage.copy_entry_into(source, projected)?;
    projected.set_points(target, &pixels)?;
    projected.set_z_index(target, 0, false);
    Ok(ProjectedFamily {
        roots: vec![target],
        points: 6,
    })
}

#[cfg(test)]
mod tests;
