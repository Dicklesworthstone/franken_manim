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

fn append_face(stage: &mut Stage, points: [[f32; 3]; 3], color: [f32; 4], depth: bool) -> Mob {
    let (source, original) = make_surface(
        &points.map(|p| (p, color)),
        RenderPrimitive::TriangleMesh,
        None,
    );
    let mesh = source.copy_entry_into(original, stage).unwrap();
    stage.uniforms_mut(mesh).unwrap().depth_test = depth;
    stage.add_to_scene(mesh).unwrap();
    mesh
}

#[test]
fn earlier_depth_writes_clip_crossing_translucent_faces_on_the_native_camera() {
    use fmn_render::{
        EngineIdentity, FrameConfig, RetainedFrameRenderer, RetainedFrameRendererConfig, ScreenMap,
        Tiling, Viewport,
    };
    let mut stage = Stage::new();
    let xy = [[-3., -2.], [3., -2.], [0., 3.]];
    append_face(&mut stage, xy.map(|[x, y]| [x, y, 0.]), RED, true);
    // Painter-only layers may be interleaved with depth writers.
    append_face(
        &mut stage,
        xy.map(|[x, y]| [x, y, 0.]),
        [0., 1., 0., 0.25],
        false,
    );
    append_face(&mut stage, xy.map(|[x, y]| [x, y, x / 2.]), BLUE, true);
    let camera = camera();
    let paths = project_svg_stage(&stage, &camera, SvgLimits::default()).unwrap();
    let config = RetainedFrameRendererConfig {
        frame: FrameConfig::new(
            Viewport {
                width: 320,
                height: 180,
            },
            ScreenMap {
                origin: [160., 90.],
                scale: 1.,
                y_up: true,
            },
            camera.background(),
        ),
        tiling: Tiling {
            macro_tile: 16,
            fine_tile: 8,
        },
        engine: EngineIdentity::certified(),
        threads: 1,
    };
    let mut renderer = RetainedFrameRenderer::new(config).unwrap();
    renderer.render_with_camera(&stage, &camera).unwrap();
    let reference = renderer.frame().plane(0).to_vec();
    renderer.render(&paths, 0).unwrap();
    let output = renderer.frame().plane(0);
    // These interior samples cover both sides of the depth crossing. The
    // native z buffer provides the independent visibility and blending oracle.
    for y in 87..101 {
        for x in (137..155).chain(165..183) {
            let offset = (320 * y + x) * 8;
            assert_eq!(
                &reference[offset..offset + 8],
                &output[offset..offset + 8],
                "{x},{y}"
            );
        }
    }
    let at = |x: usize| (92 * 320 + x) * 8;
    assert_ne!(
        &reference[at(147)..at(147) + 8],
        &reference[at(173)..at(173) + 8]
    );
}

#[test]
fn transparent_depth_writer_blocks_farther_faces_and_repeated_placements() {
    let mut stage = Stage::new();
    let xy = [[-2., -1.], [2., -1.], [0., 2.]];
    append_face(
        &mut stage,
        xy.map(|[x, y]| [x, y, 1.]),
        [1., 1., 1., 0.],
        true,
    );
    let hidden = append_face(&mut stage, xy.map(|[x, y]| [x, y, -1.]), BLUE, true);
    let red = append_face(&mut stage, xy.map(|[x, y]| [x, y, 2.]), RED, true);
    stage.add_many_to_scene(&[hidden, red, red]).unwrap();
    let paths = project_svg_stage(&stage, &camera(), SvgLimits::default()).unwrap();
    // The second draw of the red triangle ties the earlier writer.
    assert_eq!(palette(&paths), [RED]);
}

#[test]
fn depth_occlusion_creates_a_partial_face_with_a_hole() {
    let mut stage = Stage::new();
    append_face(
        &mut stage,
        [[-0.3, -0.3, 1.], [0.3, -0.3, 1.], [0., 0.3, 1.]],
        RED,
        true,
    );
    append_face(
        &mut stage,
        [[-3., -2., 0.], [3., -2., 0.], [0., 3., 0.]],
        BLUE,
        true,
    );
    let camera = camera();
    let polygon_area = |path: &[[f64; 3]]| {
        let path = fmn_geom::QuadPath::from_points(path.to_vec()).unwrap();
        path.subpaths()
            .iter()
            .map(|ring| {
                let anchors: Vec<_> = ring.iter().step_by(2).collect();
                anchors
                    .windows(2)
                    .map(|p| p[0][0] * p[1][1] - p[0][1] * p[1][0])
                    .sum::<f64>()
                    .abs()
                    * 0.5
            })
            .sum::<f64>()
    };
    let output = project_svg_stage(&stage, &camera, SvgLimits::default()).unwrap();
    assert_eq!(output.roots().len(), 2);
    let outside =
        fmn_geom::QuadPath::from_points(output.get_points(output.roots()[1]).unwrap()).unwrap();
    assert!(outside.subpaths().len() > 1);
    let visible: f64 = output
        .roots()
        .iter()
        .map(|m| polygon_area(&output.get_points(*m).unwrap()))
        .sum();
    let mut outer = Stage::new();
    append_face(
        &mut outer,
        [[-3., -2., 0.], [3., -2., 0.], [0., 3., 0.]],
        BLUE,
        false,
    );
    let uncut = project_svg_stage(&outer, &camera, SvgLimits::default()).unwrap();
    let full = polygon_area(&uncut.get_points(uncut.roots()[0]).unwrap());
    assert!((visible - full).abs() < 0.01, "{visible} vs {full}");
    assert!(matches!(
        project_svg_stage(
            &stage,
            &camera,
            SvgLimits {
                max_shapes: 2,
                max_points: 14
            }
        ),
        Err(SvgProjectionError::GeometryLimit)
    ));
}
