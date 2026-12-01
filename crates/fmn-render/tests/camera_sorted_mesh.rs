//! Camera-relative translucent triangle order survives native capture and restore.
use fmn_core::color::LinearRgba;
use fmn_mobject::{
    FamilyCheckpoint, Mob, Mobject, RecordBuffer, RecordSchema, RenderPrimitive, Snapshot, Stage,
};
use fmn_render::{
    Camera, CameraConfig, EngineIdentity, FrameConfig, RetainedFrameRenderer,
    RetainedFrameRendererConfig, ScreenMap, Tiling, Viewport,
};

fn layers(near_first: bool) -> (Stage, Mob) {
    let schema = RecordSchema::new(
        &[("point", 3), ("d_normal_point", 3), ("rgba", 4)],
        &["point"],
        &["point", "d_normal_point"],
    )
    .unwrap();
    let mut buffer = RecordBuffer::new(schema, 6).unwrap();
    for face in 0..2 {
        let (z, rgba) = if (face == 0) == near_first {
            (0.5, [1., 0., 0., 0.6])
        } else {
            (-0.5, [0., 0., 1., 0.6])
        };
        for (corner, [x, y]) in [[-2., -1.5], [2., -1.5], [0., 1.5]].into_iter().enumerate() {
            let row = 3 * face + corner;
            assert!(buffer.write(row, "point", &[x, y, z]));
            assert!(buffer.write(row, "d_normal_point", &[x, y, z + 1.]));
            assert!(buffer.write(row, "rgba", &rgba));
        }
    }
    let mut stage = Stage::new();
    let root = stage
        .add(Mobject::from_buffer(buffer).with_render_primitive(RenderPrimitive::TriangleMesh));
    stage.add_to_scene(root).unwrap();
    (stage, root)
}

fn renderer(threads: usize) -> (RetainedFrameRenderer, Camera) {
    let background = LinearRgba {
        r: 0.,
        g: 0.,
        b: 0.,
        a: 0.,
    };
    let camera = Camera::new(CameraConfig {
        resolution: (64, 48),
        background,
        ..CameraConfig::default()
    })
    .unwrap();
    let renderer = RetainedFrameRenderer::new(RetainedFrameRendererConfig {
        frame: FrameConfig::new(
            Viewport {
                width: 64,
                height: 48,
            },
            ScreenMap {
                origin: [32., 24.],
                scale: 5.,
                y_up: true,
            },
            background,
        ),
        tiling: Tiling {
            macro_tile: 16,
            fine_tile: 8,
        },
        engine: EngineIdentity::certified(),
        threads,
    })
    .unwrap();
    (renderer, camera)
}

fn pixels(renderer: &mut RetainedFrameRenderer, stage: &Stage, camera: &Camera) -> Vec<u8> {
    renderer.render_with_camera(stage, camera).unwrap();
    renderer.frame().plane(0).to_vec()
}

#[test]
fn translucent_triangle_mesh_tracks_the_frozen_camera_and_survives_checkpoints() {
    let (mut stage, root) = layers(true);
    let legacy = stage.snapshot_bytes().unwrap();
    let legacy_family = stage.checkpoint_family(root).unwrap().to_bytes().unwrap();
    stage.set_surface_camera_sorting(root, true).unwrap();
    let snapshot = stage.snapshot_bytes().unwrap();
    let family = stage.checkpoint_family(root).unwrap().to_bytes().unwrap();
    let minor = |bytes: &[u8]| u16::from_le_bytes(bytes[10..12].try_into().unwrap());
    assert_eq!((minor(&legacy), minor(&snapshot)), (8, 12));
    assert_eq!((minor(&legacy_family), minor(&family)), (0, 1));

    let mut restored = Stage::new();
    let decoded = Snapshot::from_bytes(&snapshot, &restored).unwrap();
    restored.restore(&decoded.snapshot);
    assert_eq!(restored.snapshot_bytes().unwrap(), snapshot);

    stage.set_surface_camera_sorting(root, false).unwrap();
    assert_eq!(stage.snapshot_bytes().unwrap(), legacy);
    assert_eq!(
        stage.checkpoint_family(root).unwrap().to_bytes().unwrap(),
        legacy_family
    );
    let decoded = FamilyCheckpoint::from_bytes(&family, &stage).unwrap();
    stage.restore_family_checkpoint(&decoded).unwrap();
    assert_eq!(stage.snapshot_bytes().unwrap(), snapshot);

    for threads in [1, 4] {
        let (mut raster, mut camera) = renderer(threads);
        for (phi, near_first) in [(0., false), (std::f64::consts::PI, true), (0., false)] {
            camera
                .frame_mut()
                .set_euler_angles(None, Some(phi), None)
                .unwrap();
            let mut oracle = renderer(1).0;
            let expected = pixels(&mut oracle, &layers(near_first).0, &camera);
            let wrong_order = pixels(&mut oracle, &layers(!near_first).0, &camera);
            assert_ne!(
                expected, wrong_order,
                "overlapping faces must expose draw order"
            );
            assert_eq!(pixels(&mut raster, &stage, &camera), expected);
            if !near_first {
                stage.set_surface_camera_sorting(root, false).unwrap();
                assert_eq!(pixels(&mut raster, &stage, &camera), wrong_order);
                stage.set_surface_camera_sorting(root, true).unwrap();
                assert_eq!(pixels(&mut raster, &stage, &camera), expected);
            }
            assert_eq!(pixels(&mut raster, &restored, &camera), expected);
        }
    }
}

#[test]
fn fixed_mesh_order_replaces_camera_sorting_and_keeps_frozen_captures_isolated() {
    let (mut stage, root) = layers(true);
    let (mut raster, mut camera) = renderer(1);
    let records = stage.get(root).unwrap().buffer.read_column("point").unwrap();
    stage.set_surface_camera_sorting(root, true).unwrap();
    stage.set_surface_face_order(root, &[1, 0]).unwrap();
    let saved = stage.snapshot();
    let copy = stage.copy_family(root).unwrap();
    for phi in [0., std::f64::consts::PI] {
        camera.frame_mut().set_euler_angles(None, Some(phi), None).unwrap();
        let oracle = pixels(&mut renderer(1).0, &layers(false).0, &camera);
        assert_eq!(pixels(&mut raster, &stage, &camera), oracle);
    }
    for invalid in [&[0][..], &[0, 0], &[1, 2]] {
        assert!(stage.set_surface_face_order(root, invalid).is_err());
        assert_eq!(stage.get(root).unwrap().buffer.surface_face_order(), Some(&[1, 0][..]));
    }
    stage.set_surface_face_order(root, &[0, 1]).unwrap();
    assert!(stage.get(root).unwrap().buffer.surface_face_order().is_none());
    assert_eq!(stage.get(copy).unwrap().buffer.surface_face_order(), Some(&[1, 0][..]));
    let canonical = pixels(&mut raster, &stage, &camera);
    stage.restore(&saved);
    assert_ne!(canonical, pixels(&mut raster, &stage, &camera));
    assert_eq!(stage.get(root).unwrap().buffer.read_column("point").unwrap(), records);
    stage.set_surface_camera_sorting(root, true).unwrap();
    assert!(stage.get(root).unwrap().buffer.surface_face_order().is_none());
}

#[test]
fn grid_face_permutation_precedes_hole_culling_and_resets_on_equal_count_regrid() {
    use fmn_mobject::stage::with_surface_validity;
    let schema = RecordSchema::new(
        &[("point", 3), ("d_normal_point", 3), ("rgba", 4)],
        &["point"], &["point", "d_normal_point"],
    ).unwrap();
    let mut grid = RecordBuffer::new(schema.clone(), 8).unwrap();
    for row in 0..8 {
        let x = if row % 2 == 0 { -2. } else { 2. };
        let y = if row < 4 { -1.5 } else { 1.5 };
        let rgb = [[1., 0., 0.], [1., 0., 0.], [0., 0., 1.], [0., 1., 0.]][row % 4];
        assert!(grid.write(row, "point", &[x, y, 0.]));
        assert!(grid.write(row, "d_normal_point", &[x, y, 1.]));
        assert!(grid.write(row, "rgba", &[rgb[0], rgb[1], rgb[2], 0.55]));
    }
    // Missing 0 and 7 remove canonical faces 0 and 5. Build an independent
    // triangle soup in the *visible* painter order for the other four faces.
    let ordered = [2, 6, 3, 1, 5, 2, 1, 4, 5, 2, 5, 6];
    let mut soup = RecordBuffer::new(schema, ordered.len()).unwrap();
    for (dst, src) in ordered.into_iter().enumerate() {
        for field in ["point", "d_normal_point", "rgba"] {
            assert!(soup.write(dst, field, &grid.read(src, field).unwrap()));
        }
    }
    let mut oracle = Stage::new();
    let mesh = oracle.add(Mobject::from_buffer(soup).with_render_primitive(RenderPrimitive::TriangleMesh));
    oracle.add_to_scene(mesh).unwrap();

    let masked = with_surface_validity(&grid, &[0., 1., 1., 1., 1., 1., 1., 0.]).unwrap();
    let mut stage = Stage::new();
    let root = stage.add(Mobject::from_buffer(masked).with_render_primitive(RenderPrimitive::SurfaceGrid { resolution: (2, 4) }));
    stage.add_to_scene(root).unwrap();
    let (mut raster, camera) = renderer(1);
    let expected = pixels(&mut raster, &oracle, &camera);
    let canonical = pixels(&mut raster, &stage, &camera);
    assert_ne!(canonical, expected, "the folded grid must expose order in its pixels");
    stage.set_surface_face_order(root, &[5, 4, 2, 0, 1, 3]).unwrap();
    assert_eq!(pixels(&mut raster, &stage, &camera), expected);
    assert_eq!(pixels(&mut renderer(4).0, &stage, &camera), expected);
    stage.resample_surface_grid(root, (4, 2)).unwrap();
    assert!(stage.get(root).unwrap().buffer.surface_face_order().is_none());
}

#[test]
fn retagged_and_replaced_buffers_do_not_apply_foreign_face_orders() {
    let (mut stage, mesh) = layers(true);
    stage.set_surface_face_order(mesh, &[1, 0]).unwrap();
    let detached = stage.get(mesh).unwrap().buffer.deep_clone();
    let grid_kind = RenderPrimitive::SurfaceGrid { resolution: (2, 3) };
    let grid = stage.add(Mobject::from_buffer(detached).with_render_primitive(grid_kind));
    assert!(stage.get(grid).unwrap().buffer.surface_face_order().is_none());

    // Directly replacing a public buffer bypasses builders. The renderer and
    // durable writer still interpret topology exclusively for the current entry.
    let detached = stage.get(mesh).unwrap().buffer.deep_clone();
    stage.get_mut(grid).unwrap().buffer = detached;
    assert!(stage.get(grid).unwrap().buffer.surface_face_order_for(grid_kind).is_none());
    let bytes = stage.snapshot_bytes().unwrap();
    let mut restored = Stage::new();
    let decoded = Snapshot::from_bytes(&bytes, &restored).unwrap();
    restored.restore(&decoded.snapshot);
    assert_eq!(restored.snapshot_bytes().unwrap(), bytes);
}
