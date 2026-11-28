use super::*;
use crate::{
    CameraConfig,
    svg::{SvgLimits, project_svg_stage},
};
use fmn_mobject::{
    ImageResource, ImageSampler, Mobject, RecordBuffer, RecordSchema, RenderPrimitive,
};

fn image_stage() -> (Stage, Mob) {
    let schema = RecordSchema::new(
        &[("point", 3), ("im_coords", 2), ("opacity", 1)],
        &["point"],
        &["point"],
    )
    .unwrap();
    let mut buffer = RecordBuffer::new(schema, 6).unwrap();
    for (row, [u, v]) in UV.into_iter().enumerate() {
        buffer.write(row, "point", &[2.0 * u - 1.0, 1.0 - 2.0 * v, 0.0]);
        buffer.write(row, "im_coords", &[u, v]);
        buffer.write(row, "opacity", &[0.5]);
    }
    let resource = ImageResource::rgba8(
        2,
        2,
        vec![128; 16],
        ImageColorSpace::Srgb,
        ImageSampler::default(),
    )
    .unwrap();
    let mut stage = Stage::new();
    let mob = stage.add(Mobject::from_buffer(buffer).with_image_resource(resource));
    stage.add_to_scene(mob).unwrap();
    (stage, mob)
}

fn camera() -> Camera {
    Camera::new(CameraConfig {
        resolution: (640, 360),
        ..CameraConfig::default()
    })
    .unwrap()
}

#[test]
fn affine_images_follow_pan_zoom_rotation_and_fractional_camera_attachment() {
    let (mut stage, mob) = image_stage();
    stage.shift(mob, [1.5, -0.75, 0.0]);
    stage.stretch(mob, -1.25, 0);
    let before = stage.get_points(mob).unwrap();
    let source_resource = stage.get(mob).unwrap().image_resource().unwrap();
    let source_pixels = source_resource.pixels().as_ptr();
    let mut camera = camera();
    camera.frame_mut().set_center([0.7, -0.2, 0.1]).unwrap();
    camera.frame_mut().set_height(5.0).unwrap();
    camera.frame_mut().rotate(0.4, [0.0, 0.0, 1.0]).unwrap();
    for fixed in [0.0, 0.5, 1.0] {
        stage.uniforms_mut(mob).unwrap().is_fixed_in_frame = fixed;
        let projected = project_svg_stage(&stage, &camera, SvgLimits::default()).unwrap();
        let target = projected.roots()[0];
        let entry = projected.get(target).unwrap();
        assert_eq!(entry.render_primitive(), RenderPrimitive::ImageQuad);
        assert_eq!(
            entry.image_resource().unwrap().pixels().as_ptr(),
            source_pixels
        );
        for (row, point) in before.iter().enumerate() {
            let expected = camera.project(*point, fixed).pixel((640, 360)).unwrap();
            let actual = entry.buffer.read(row, "point").unwrap();
            assert!(
                (f64::from(actual[0]) - (expected[0] - 320.0))
                    .hypot(f64::from(actual[1]) - (180.0 - expected[1]))
                    < 0.001
            );
            assert_eq!(entry.buffer.read(row, "im_coords").unwrap(), UV[row]);
            assert_eq!(entry.buffer.read(row, "opacity").unwrap(), [0.5]);
        }
        assert_eq!(stage.get_points(mob).unwrap(), before);
    }
}

#[test]
fn projective_images_are_refused_but_fixed_overlays_remain_affine() {
    let (mut stage, mob) = image_stage();
    let mut tilted = camera();
    tilted.frame_mut().rotate(0.4, [1.0, 0.0, 0.0]).unwrap();
    let error = project_svg_stage(&stage, &tilted, SvgLimits::default())
        .err()
        .unwrap();
    assert!(error.to_string().contains("projective image"), "{error}");
    stage.uniforms_mut(mob).unwrap().is_fixed_in_frame = 1.0;
    let projected = project_svg_stage(&stage, &tilted, SvgLimits::default()).unwrap();
    let reference = project_svg_stage(&stage, &camera(), SvgLimits::default()).unwrap();
    assert_eq!(
        projected.get_points(projected.roots()[0]),
        reference.get_points(reference.roots()[0])
    );
}

#[test]
fn native_image_refusals_leave_the_authored_stage_unchanged() {
    for (name, values, expected) in [
        ("im_coords", vec![0.5, 0.5], "UVs"),
        ("opacity", vec![0.25], "per-vertex"),
        ("point", vec![1.5, -1.0, 0.0], "non-affine"),
    ] {
        let (mut stage, mob) = image_stage();
        stage.get_mut(mob).unwrap().buffer.write(3, name, &values);
        let before = stage.get_points(mob).unwrap();
        let error = project_svg_stage(&stage, &camera(), SvgLimits::default())
            .err()
            .unwrap();
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(stage.get_points(mob).unwrap(), before);
    }
    let (mut stage, mob) = image_stage();
    stage.uniforms_mut(mob).unwrap().clip_planes[0] = [1.0, 0.0, 0.0, 0.0];
    assert!(
        project_svg_stage(&stage, &camera(), SvgLimits::default())
            .err()
            .unwrap()
            .to_string()
            .contains("clipped image")
    );
    stage.uniforms_mut(mob).unwrap().clip_planes = [[0.0; 4]; 4];
    stage.shift(mob, [0.0, 0.0, 1e5]);
    assert!(
        project_svg_stage(&stage, &camera(), SvgLimits::default())
            .err()
            .unwrap()
            .to_string()
            .contains("depth or horizon")
    );
    let (mut stage, mob) = image_stage();
    stage
        .get_mut(mob)
        .unwrap()
        .buffer
        .write(3, "point", &[f32::INFINITY, 0.0, 0.0]);
    assert!(
        project_svg_stage(&stage, &camera(), SvgLimits::default())
            .err()
            .unwrap()
            .to_string()
            .contains("non-finite")
    );
}

#[test]
fn image_geometry_and_malformed_schema_are_checked_before_projection() {
    let (stage, _) = image_stage();
    for limits in [
        SvgLimits {
            max_points: 5,
            max_shapes: 1,
        },
        SvgLimits {
            max_points: 6,
            max_shapes: 0,
        },
    ] {
        assert!(matches!(
            project_svg_stage(&stage, &camera(), limits),
            Err(SvgProjectionError::GeometryLimit)
        ));
    }
    let schema = RecordSchema::new(
        &[("point", 3), ("im_coords", 1), ("opacity", 1)],
        &["point"],
        &["point"],
    )
    .unwrap();
    let buffer = RecordBuffer::new(schema, 6).unwrap();
    let resource = ImageResource::rgba8(
        1,
        1,
        vec![255; 4],
        ImageColorSpace::Srgb,
        ImageSampler::default(),
    )
    .unwrap();
    let mut stage = Stage::new();
    let mob = stage.add(Mobject::from_buffer(buffer).with_image_resource(resource));
    stage.add_to_scene(mob).unwrap();
    assert!(
        project_svg_stage(&stage, &camera(), SvgLimits::default())
            .err()
            .unwrap()
            .to_string()
            .contains("schema")
    );
}
