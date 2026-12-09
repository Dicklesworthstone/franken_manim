//! Flat surfaces retain their native geometry and painter semantics in SVG.
use fmn_mobject::{Mob, Mobject, RecordBuffer, RecordSchema, RenderPrimitive, Stage};
use fmn_render::svg::{SvgLimits, SvgProjectionError, project_svg_stage};
use fmn_render::{Camera, CameraConfig};

const RED: [f32; 4] = [1., 0., 0., 0.5];
const BLUE: [f32; 4] = [0., 0., 1., 0.75];
const FACE: [[f32; 2]; 3] = [[-1., -1.], [1., -1.], [1., 1.]];

fn make_surface(
    points: &[([f32; 3], [f32; 4])],
    primitive: RenderPrimitive,
    validity: Option<&[f32]>,
) -> (Stage, Mob) {
    let schema = RecordSchema::new(
        &[("point", 3), ("d_normal_point", 3), ("rgba", 4)],
        &["point"],
        &["point", "d_normal_point"],
    )
    .unwrap();
    let mut records = RecordBuffer::new(schema, points.len()).unwrap();
    for (row, &(point, rgba)) in points.iter().enumerate() {
        let [x, y, z] = point;
        assert!(records.write(row, "point", &point));
        assert!(records.write(row, "d_normal_point", &[x, y, z + 1.]));
        assert!(records.write(row, "rgba", &rgba));
    }
    if let Some(mask) = validity {
        records = fmn_mobject::stage::with_surface_validity(&records, mask).unwrap();
    }
    let mut stage = Stage::new();
    let mob = stage.add(Mobject::from_buffer(records).with_render_primitive(primitive));
    stage.add_to_scene(mob).unwrap();
    (stage, mob)
}

fn camera() -> Camera {
    Camera::new(CameraConfig {
        resolution: (320, 180),
        ..CameraConfig::default()
    })
    .unwrap()
}

fn palette(projected: &Stage) -> Vec<Vec<f32>> {
    projected
        .roots()
        .iter()
        .map(|mob| {
            let entry = projected.get(*mob).unwrap();
            assert_eq!(entry.render_primitive(), RenderPrimitive::Vector);
            let path = projected.get_points(*mob).unwrap();
            assert_eq!(path.len(), 7);
            assert_eq!(path[0], path[6]);
            entry.buffer.read(0, "fill_rgba").unwrap()
        })
        .collect()
}

#[test]
fn camera_sorted_and_authored_orders_preserve_translucent_face_colors() {
    let faces = [(0.5, RED), (-0.5, BLUE)]
        .into_iter()
        .flat_map(|(z, color)| FACE.map(|[x, y]| ([x, y, z], color)))
        .collect::<Vec<_>>();
    let (mut stage, mob) = make_surface(&faces, RenderPrimitive::CameraSortedTriangleMesh, None);
    let mut camera = camera();
    for (angle, expected) in [(0., [BLUE, RED]), (std::f64::consts::PI, [RED, BLUE])] {
        camera
            .frame_mut()
            .set_euler_angles(None, Some(angle), None)
            .unwrap();
        let projected = project_svg_stage(&stage, &camera, SvgLimits::default()).unwrap();
        assert_eq!(palette(&projected), expected);
    }
    stage.set_surface_face_order(mob, &[1, 0]).unwrap();
    let ordered = project_svg_stage(&stage, &camera, SvgLimits::default()).unwrap();
    assert_eq!(palette(&ordered), [BLUE, RED]);
}

#[test]
fn clipped_face_is_a_bounded_polygon_with_no_coverage_across_the_cut() {
    let points = FACE.map(|[x, y]| ([x, y, 0.], RED));
    let (mut stage, mob) = make_surface(&points, RenderPrimitive::TriangleMesh, None);
    stage.uniforms_mut(mob).unwrap().clip_planes[0] = [1., 0., 0., 0.];
    let camera = camera();
    let projected = project_svg_stage(&stage, &camera, SvgLimits::default()).unwrap();
    assert_eq!(palette(&projected), [RED, RED]);
    let mut area = 0.;
    for &path in projected.roots() {
        let p = projected.get_points(path).unwrap();
        assert!(p.iter().all(|v| v[0] >= 0.));
        area += 0.5
            * ((p[2][0] - p[0][0]) * (p[4][1] - p[0][1])
                - (p[2][1] - p[0][1]) * (p[4][0] - p[0][0]))
                .abs();
    }
    let origin = camera
        .project([0., 0., 0.], 0.)
        .pixel(camera.pixel_shape())
        .unwrap();
    let unit = camera
        .project([1., 1., 0.], 0.)
        .pixel(camera.pixel_shape())
        .unwrap();
    assert!((area - 1.5 * (unit[0] - origin[0]) * (origin[1] - unit[1])).abs() < 1e-3);
    for limits in [
        SvgLimits {
            max_points: 13,
            max_shapes: 2,
        },
        SvgLimits {
            max_points: 14,
            max_shapes: 1,
        },
    ] {
        assert!(matches!(
            project_svg_stage(&stage, &camera, limits),
            Err(SvgProjectionError::GeometryLimit)
        ));
    }
    stage.uniforms_mut(mob).unwrap().clip_planes[0][3] = -2.;
    let hidden = project_svg_stage(
        &stage,
        &camera,
        SvgLimits {
            max_points: 3,
            max_shapes: 0,
        },
    )
    .unwrap();
    assert!(hidden.roots().is_empty());
}

#[test]
fn validity_holes_discard_grid_triangles_and_varying_visible_paint_is_refused() {
    let points = [
        ([-1., -1., 0.], BLUE),
        ([-1., 1., 0.], RED),
        ([1., -1., 0.], RED),
        ([1., 1., 0.], RED),
    ];
    let (mut stage, mob) = make_surface(
        &points,
        RenderPrimitive::SurfaceGrid { resolution: (2, 2) },
        Some(&[0., 1., 1., 1.]),
    );
    let camera = camera();
    assert_eq!(
        palette(&project_svg_stage(&stage, &camera, SvgLimits::default()).unwrap()),
        [RED]
    );
    stage.get_mut(mob).unwrap().buffer.write(3, "rgba", &BLUE);
    let before = stage.snapshot_bytes().unwrap();
    assert!(
        matches!(project_svg_stage(&stage, &camera, SvgLimits::default()),
                     Err(SvgProjectionError::Unsupported(reason)) if reason.contains("per-vertex surface color"))
    );
    assert_eq!(stage.snapshot_bytes().unwrap(), before);
}
