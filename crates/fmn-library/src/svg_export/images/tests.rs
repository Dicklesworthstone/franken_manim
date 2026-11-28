use super::*;
use crate::{
    ImageMobject,
    svg_export::{
        stage_svg_document, stage_svg_document_with_background,
        stage_svg_document_with_background_and_limit, stage_svg_shapes,
    },
};
use fmn_codec::{PngLimits, decode_png};
use fmn_core::color::LinearRgba;
use fmn_mobject::{ImageSampler, Mobject};

const PIXELS: [u8; 16] = [
    255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 64, 255, 255, 255, 0,
];

fn image_stage(sampler: ImageSampler) -> (Stage, Mob) {
    let resource =
        ImageResource::rgba8(2, 2, PIXELS.to_vec(), ImageColorSpace::Srgb, sampler).unwrap();
    let mut stage = Stage::new();
    let mob = stage.add(
        ImageMobject::from_resource(resource)
            .unwrap()
            .with_height(2.0)
            .with_opacity(0.5),
    );
    stage.add_to_scene(mob).unwrap();
    (stage, mob)
}

fn image(stage: &Stage, mob: Mob) -> SvgEmbeddedImage {
    export(
        stage,
        mob,
        1.0,
        &mut ImageBudget::new(super::super::MAX_SVG_IMAGE_BYTES),
    )
    .unwrap()
}

#[test]
fn embedded_png_preserves_all_corner_colors_alpha_and_wrapped_border_texels() {
    for wrap_u in [
        ImageWrap::Repeat,
        ImageWrap::ClampToEdge,
        ImageWrap::MirroredRepeat,
    ] {
        for wrap_v in [
            ImageWrap::Repeat,
            ImageWrap::ClampToEdge,
            ImageWrap::MirroredRepeat,
        ] {
            let (stage, mob) = image_stage(ImageSampler { wrap_u, wrap_v });
            let embedded = image(&stage, mob);
            assert_eq!(embedded.transform, [2.0, 0.0, 0.0, 2.0, -1.0, -1.0]);
            assert_eq!(embedded.bounds, [-0.5, -0.5, 2.0, 2.0]);
            assert_eq!(embedded.opacity, 0.5);
            let decoded = decode_png(&embedded.png, &PngLimits::default()).unwrap();
            assert_eq!((decoded.width, decoded.height), (4, 4));
            let indices = |wrap| {
                if wrap == ImageWrap::Repeat {
                    [1, 0, 1, 0]
                } else {
                    [0, 0, 1, 1]
                }
            };
            for (y, source_y) in indices(wrap_v).into_iter().enumerate() {
                for (x, source_x) in indices(wrap_u).into_iter().enumerate() {
                    let actual = (y * 4 + x) * 4;
                    let source = (source_y * 2 + source_x) * 4;
                    assert_eq!(
                        &decoded.rgba[actual..actual + 4],
                        &PIXELS[source..source + 4]
                    );
                }
            }
        }
    }
}

#[test]
fn mirrored_rotated_and_sheared_image_corners_follow_the_affine_map() {
    let (mut stage, mob) = image_stage(ImageSampler::default());
    let before = stage.get_points(mob).unwrap();
    let transformed: Vec<_> = before
        .iter()
        .map(|[x, y, _]| [2.0 - 0.7 * x + 0.3 * y, -1.0 + 1.2 * x + 0.8 * y, 0.0])
        .collect();
    stage.set_points(mob, &transformed).unwrap();
    let stored = stage.get_points(mob).unwrap();
    let embedded = image(&stage, mob);
    let [a, b, c, d, e, f] = embedded.transform;
    for (point, [u, v]) in stored.iter().zip(UV) {
        let u = f64::from(u);
        let v = f64::from(v);
        assert!((a * u + c * v + e - point[0]).abs() < 1e-6);
        assert!((b * u + d * v + f + point[1]).abs() < 1e-6);
    }
    assert!(a * d - b * c < 0.0, "reflections stay reflections");
    assert_eq!(stage.get_points(mob).unwrap(), stored);
}

fn decode_data_uri(document: &str) -> Vec<u8> {
    let text = document
        .split("href=\"data:image/png;base64,")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let mut decoded = Vec::new();
    let digit = |value: u8| match value {
        b'A'..=b'Z' => value - b'A',
        b'a'..=b'z' => value - b'a' + 26,
        b'0'..=b'9' => value - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        b'=' => 0,
        _ => u8::MAX,
    };
    for block in text.as_bytes().as_chunks::<4>().0 {
        let values = [
            digit(block[0]),
            digit(block[1]),
            digit(block[2]),
            digit(block[3]),
        ];
        assert!(values.iter().all(|value| *value < 64));
        decoded.push((values[0] << 2) | (values[1] >> 4));
        if block[2] != b'=' {
            decoded.push((values[1] << 4) | (values[2] >> 2));
        }
        if block[3] != b'=' {
            decoded.push((values[2] << 6) | values[3]);
        }
    }
    decoded
}

#[test]
fn shared_document_emitter_keeps_images_between_vectors_and_background_first() {
    let mut stage = Stage::new();
    let back = stage.add(crate::Circle::new().radius(2.0).build());
    let picture = stage.add(
        ImageMobject::from_rgba8(2, 2, PIXELS.to_vec())
            .unwrap()
            .with_opacity(0.5),
    );
    let front = stage.add(crate::Circle::new().radius(0.25).build());
    stage.add_many_to_scene(&[back, picture, front]).unwrap();
    let svg = stage_svg_document_with_background(
        &stage,
        160.0,
        90.0,
        16.0,
        9.0,
        Some(LinearRgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        }),
    )
    .unwrap();
    let positions: Vec<_> = svg
        .match_indices("<path ")
        .map(|(index, _)| index)
        .collect();
    assert_eq!(positions.len(), 3);
    let image_position = svg.find("<image ").unwrap();
    assert!(positions[1] < image_position && image_position < positions[2]);
    assert!(svg.contains("overflow=\"hidden\""));
    assert!(svg.contains("opacity=\"0.5\""));
    let png = decode_data_uri(&svg);
    let decoded = decode_png(&png, &PngLimits::default()).unwrap();
    assert_eq!(&decoded.rgba[(4 + 1) * 4..(4 + 2) * 4], &PIXELS[..4]);
    assert!(!svg.contains("xlink:href"));
    assert_eq!(
        svg,
        stage_svg_document_with_background(
            &stage,
            160.0,
            90.0,
            16.0,
            9.0,
            Some(LinearRgba {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0
            })
        )
        .unwrap()
    );
}

#[test]
fn vector_only_documents_retain_the_existing_emitter_bytes() {
    let mut stage = Stage::new();
    let mob = stage.add(crate::Circle::new().build());
    stage.add_to_scene(mob).unwrap();
    let expected = fmn_geom::emit_svg(
        &stage_svg_shapes(&stage, 160.0, 16.0).unwrap(),
        160.0,
        90.0,
        Some([-8.0, -4.5, 16.0, 9.0]),
    );
    assert_eq!(
        stage_svg_document(&stage, 160.0, 90.0, 16.0, 9.0).unwrap(),
        expected
    );
    assert_eq!(
        stage_svg_document_with_background_and_limit(&stage, 160.0, 90.0, 16.0, 9.0, None, 0)
            .unwrap(),
        expected
    );
}

#[test]
fn image_byte_limits_are_preflighted_and_charge_repeated_placements() {
    let (stage, mob) = image_stage(ImageSampler::default());
    assert!(matches!(
        stage_svg_document_with_background_and_limit(&stage, 16.0, 9.0, 16.0, 9.0, None, 1),
        Err(SvgExportError::ImageLimit)
    ));
    let mut measure = ImageBudget::new(usize::MAX);
    measure.charge(4, 4).unwrap();
    let charge = usize::MAX - measure.remaining;
    let mut budget = ImageBudget::new(charge);
    export(&stage, mob, 1.0, &mut budget).unwrap();
    assert!(matches!(
        export(&stage, mob, 1.0, &mut budget),
        Err(SvgExportError::ImageLimit)
    ));
    assert!(matches!(
        ImageBudget::new(usize::MAX).charge(u32::MAX, u32::MAX),
        Err(SvgExportError::ImageLimit)
    ));
}

#[test]
fn image_clip_admission_uses_the_native_plane_normal_and_rejects_nonfinite_lanes() {
    let (mut stage, mob) = image_stage(ImageSampler::default());
    let expected = image(&stage, mob);
    for distance in [-2.0, 2.0] {
        stage.uniforms_mut(mob).unwrap().clip_planes[0] = [0.0, 0.0, 0.0, distance];
        assert_eq!(image(&stage, mob), expected);
    }
    for plane in [[1.0, 0.0, 0.0, 0.0], [0.0, 0.0, 0.0, f64::NAN]] {
        stage.uniforms_mut(mob).unwrap().clip_planes[0] = plane;
        assert!(matches!(
            export(&stage, mob, 1.0, &mut ImageBudget::new(100_000)),
            Err(SvgExportError::Unsupported(_))
        ));
    }
}

#[test]
fn unsupported_image_effects_are_named_instead_of_silently_flattened() {
    for (name, value, expected) in [
        ("im_coords", vec![2.0, 0.0], "UVs"),
        ("opacity", vec![0.2], "per-vertex"),
        ("point", vec![1.5, -1.0, 0.0], "non-affine"),
    ] {
        let (mut stage, mob) = image_stage(ImageSampler::default());
        assert!(stage.get_mut(mob).unwrap().buffer.write(3, name, &value));
        let error = export(&stage, mob, 1.0, &mut ImageBudget::new(100_000)).unwrap_err();
        assert!(matches!(error, SvgExportError::Unsupported(_)));
        assert!(error.to_string().contains(expected), "{error}");
    }
    for color_space in [ImageColorSpace::Linear, ImageColorSpace::Gamma(45455)] {
        let resource =
            ImageResource::rgba8(2, 2, PIXELS.to_vec(), color_space, ImageSampler::default())
                .unwrap();
        let mut stage = Stage::new();
        let mob = stage.add(ImageMobject::from_resource(resource).unwrap());
        assert!(
            export(&stage, mob, 1.0, &mut ImageBudget::new(100_000))
                .unwrap_err()
                .to_string()
                .contains("sRGB")
        );
    }
    let (mut stage, mob) = image_stage(ImageSampler::default());
    let resource = stage.get(mob).unwrap().image_resource().unwrap().clone();
    stage
        .set_image_resource(
            mob,
            Some(resource.clone().with_dark_image(resource).unwrap()),
        )
        .unwrap();
    assert!(
        export(&stage, mob, 1.0, &mut ImageBudget::new(100_000))
            .unwrap_err()
            .to_string()
            .contains("light/dark")
    );
    stage.set_image_resource(mob, None).unwrap();
    assert!(
        export(&stage, mob, 1.0, &mut ImageBudget::new(100_000))
            .unwrap_err()
            .to_string()
            .contains("missing image")
    );
    // An empty native image record contributes no visible geometry.
    let empty = stage.add(Mobject::from_buffer(
        fmn_mobject::RecordBuffer::new(
            fmn_mobject::RecordSchema::new(&[("point", 3)], &["point"], &["point"]).unwrap(),
            0,
        )
        .unwrap(),
    ));
    assert!(stage.get_points(empty).unwrap().is_empty());
}
