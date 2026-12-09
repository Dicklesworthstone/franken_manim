//! Publish flat-painted triangles from Lumen's own camera projection.

use fmn_core::types::Vec3;
use fmn_mobject::{Mob, Mobject, Stage, StageError};

use super::{GeometryBudget, ProjectedFamily, SvgProjectionError, curves, unsupported};
use crate::{Camera, RetainedFrameRendererError, SurfaceDraw, ThreeDError};

pub(super) fn project(
    stage: &Stage,
    source: Mob,
    camera: &Camera,
    budget: &mut GeometryBudget,
    output: &mut Stage,
) -> Result<ProjectedFamily, SvgProjectionError> {
    let entry = stage.get(source).ok_or(StageError::StaleHandle)?;
    if entry.image_resource().is_some() {
        return Err(unsupported("textured surface meshes require Lumen"));
    }
    let mesh = crate::retained::surface_mesh(stage, source).map_err(SvgProjectionError::Surface)?;
    let uniforms = entry.uniforms();
    let draw = SurfaceDraw {
        is_fixed_in_frame: uniforms.is_fixed_in_frame,
        clip_planes: uniforms.clip_planes,
        shading: uniforms.shading,
        depth_test: uniforms.depth_test,
        ..SurfaceDraw::new(&mesh)
    };
    // A closed three-edge quadratic path uses one anchor and three pairs
    // of controls/endpoints. Bound clipping's triangle fan before allocating it.
    let capacity = (budget.limits.max_shapes - budget.shapes)
        .min((budget.limits.max_points - budget.points) / 7);
    let triangles =
        crate::three_d::surface_triangles_for_svg(camera, draw, capacity).map_err(|error| {
            match error {
                ThreeDError::PreparationLimitExceeded { .. }
                | ThreeDError::PreparationSizeOverflow { .. } => SvgProjectionError::GeometryLimit,
                other => SvgProjectionError::Surface(RetainedFrameRendererError::ThreeD(other)),
            }
        })?;
    let (width, height) = camera.pixel_shape();
    let mut roots = Vec::new();
    for triangle in &triangles {
        let color = triangle.vertices[0].attributes.color;
        if triangle
            .vertices
            .iter()
            .any(|v| v.attributes.color != color)
        {
            return Err(unsupported("per-vertex surface color variation"));
        }
        if color[3] <= 0.0 {
            continue;
        }
        let corners = triangle.vertices.map(|v| {
            [
                v.screen[0] - 0.5 * f64::from(width),
                0.5 * f64::from(height) - v.screen[1],
            ]
        });
        let mut points: [Vec3; 7] = [[0.0; 3]; 7];
        for (i, point) in points.iter_mut().enumerate() {
            let from = corners[(i / 2) % 3];
            let to = corners[(i / 2 + 1) % 3];
            let exact = if i % 2 == 0 {
                from
            } else {
                [0.5 * (from[0] + to[0]), 0.5 * (from[1] + to[1])]
            };
            *point = curves::record(exact)?;
            if (point[0] - exact[0]).hypot(point[1] - exact[1]) > 0.05 {
                return Err(unsupported(
                    "projected triangle exceeds native SVG precision",
                ));
            }
        }
        budget.charge(7, 1)?;
        let mut path = Mobject::vector_from_points(&points);
        let rgb = [color[0], color[1], color[2]].map(fmn_frame::transfer::srgb_encode);
        path.buffer
            .write_color_lanes("fill_rgba", Some(rgb), Some(color[3]));
        roots.try_reserve(1)?;
        roots.push(output.add(path));
    }
    Ok(ProjectedFamily {
        points: roots.len() * 7,
        roots,
    })
}
