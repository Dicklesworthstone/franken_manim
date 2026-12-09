//! Publish flat-painted triangles from Lumen's own camera projection.

use fmn_core::types::Vec3;
use fmn_geom::quadpath::is_subpath_break;
use fmn_mobject::{Mob, Mobject, Stage, StageError};

use super::depth::DepthBuffer;
use super::{GeometryBudget, ProjectedFamily, SvgProjectionError, curves, unsupported};
use crate::{Camera, RetainedFrameRendererError, SurfaceDraw, ThreeDError};

pub(super) fn project(
    stage: &Stage,
    source: Mob,
    camera: &Camera,
    budget: &mut GeometryBudget,
    output: &mut Stage,
    depth: &mut DepthBuffer,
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
    let capacity = if uniforms.depth_test {
        // Hidden triangles consume preparation work without consuming output
        // paths. Keep that temporary storage bounded independently.
        budget.limits.max_points
    } else {
        (budget.limits.max_shapes - budget.shapes)
            .min((budget.limits.max_points - budget.points) / 7)
    };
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
    let initial_points = budget.points;
    for triangle in &triangles {
        let color = triangle.vertices[0].attributes.color;
        if triangle
            .vertices
            .iter()
            .any(|v| v.attributes.color != color)
        {
            return Err(unsupported("per-vertex surface color variation"));
        }
        let polygons = if uniforms.depth_test {
            depth.visible(triangle)?
        } else {
            vec![triangle.vertices.map(|v| v.screen).to_vec()]
        };
        if color[3] <= 0.0 {
            continue;
        }
        if polygons.is_empty() {
            continue;
        }
        // Paint the subregions of one authored triangle as one SVG path.
        // Independently antialiasing adjacent translucent fragments would
        // introduce seams along purely internal visibility cuts.
        let mut points: Vec<Vec3> = Vec::new();
        for mut polygon in polygons {
            let mut extra = 0;
            if let Some(&last) = points.last() {
                let mut start = None;
                for (index, &[x, y]) in polygon.iter().enumerate() {
                    let candidate =
                        curves::record([x - 0.5 * f64::from(width), 0.5 * f64::from(height) - y])?;
                    if is_subpath_break([last, last, candidate]) {
                        start = Some(index);
                        break;
                    }
                }
                let index = start.ok_or_else(|| {
                    unsupported("projected depth fragment collapses a contour break")
                })?;
                polygon.rotate_left(index);
                extra = 1;
            }
            let count = polygon.len() * 2 + 1;
            budget.charge(count + extra, usize::from(points.is_empty()))?;
            points.try_reserve(count + extra)?;
            if let Some(&last) = points.last() {
                points.push(last);
            }
            for i in 0..count {
                let from = polygon[(i / 2) % polygon.len()];
                let to = polygon[(i / 2 + 1) % polygon.len()];
                let [x, y] = if i % 2 == 0 {
                    from
                } else {
                    [0.5 * (from[0] + to[0]), 0.5 * (from[1] + to[1])]
                };
                let exact = [x - 0.5 * f64::from(width), 0.5 * f64::from(height) - y];
                let point = curves::record(exact)?;
                if (point[0] - exact[0]).hypot(point[1] - exact[1]) > 0.05 {
                    return Err(unsupported("projected face exceeds native SVG precision"));
                }
                points.push(point);
            }
        }
        let mut path = Mobject::vector_from_points(&points);
        let rgb = [color[0], color[1], color[2]].map(fmn_frame::transfer::srgb_encode);
        path.buffer
            .write_color_lanes("fill_rgba", Some(rgb), Some(color[3]));
        roots.try_reserve(1)?;
        roots.push(output.add(path));
    }
    Ok(ProjectedFamily {
        points: budget.points - initial_points,
        roots,
    })
}
