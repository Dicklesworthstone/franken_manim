//! Mixed image/vector publication through the native scene entry point.

use std::path::Path;
use std::sync::Arc;

use fmn::prelude::*;
use fmn::{SvgRenderError, SvgRenderOptions, render_svg_with_fs};
use fmn_config::config::ThreadPolicy;
use fmn_platform::fs::{FileSystem, VirtualFs};

const PIXELS: [u8; 16] = [
    255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 64, 255, 255, 0, 0,
];

struct Illustrated {
    varying_opacity: bool,
}

impl SceneConstruct for Illustrated {
    fn construct(&mut self, stage: &mut Stage<'_>) -> fmn::Result<()> {
        let underlay = stage.add(Square::new().side_length(4.0))?;
        stage.set_fill(underlay, Some(BLUE), Some(1.0), None, false);
        stage.set_stroke(underlay, None, Some(0.0), None, None, false);
        let image = stage.add(
            ImageMobject::from_rgba8(2, 2, PIXELS.to_vec())
                .unwrap()
                .with_height(3.0)
                .with_opacity(0.5),
        )?;
        if self.varying_opacity {
            assert!(
                stage
                    .arena_mut()
                    .get_mut(image)
                    .unwrap()
                    .buffer
                    .write(1, "opacity", &[0.25],)
            );
        }
        let annotation = stage.add(Square::new().side_length(0.5))?;
        stage.set_fill(annotation, Some(YELLOW), Some(1.0), None, false);
        stage.set_stroke(annotation, None, Some(0.0), None, None, false);
        stage.wait(0.25)?;
        stage.shift(image, [1.5, 0.5, 0.0]);
        Ok(())
    }
}

fn options(path: &str) -> SvgRenderOptions {
    let mut request = SvgRenderOptions::new(path).unwrap();
    request.config.camera.resolution = (160, 90);
    request.config.camera.fps = 8;
    request.config.camera.background_opacity = 0.0;
    request.typeset_cache = false;
    request
}

fn embedded_png(svg: &str) -> Vec<u8> {
    let encoded = svg
        .split_once("data:image/png;base64,")
        .expect("self-contained image data")
        .1
        .split('"')
        .next()
        .unwrap();
    let mut decoded = Vec::new();
    let (mut word, mut bits) = (0_u32, 0);
    for byte in encoded.bytes().take_while(|&byte| byte != b'=') {
        let digit = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
            .iter()
            .position(|candidate| *candidate == byte)
            .expect("valid base64 in image resource");
        word = (word << 6) | u32::try_from(digit).expect("base64 digit fits u32");
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            decoded.push(u8::try_from((word >> bits) & 255).unwrap());
        }
    }
    decoded
}

#[test]
fn native_svg_embeds_original_pixels_between_vector_layers_deterministically() {
    let fs = Arc::new(VirtualFs::new());
    let mut baseline = None;
    for threads in [1, 4, 16] {
        let path = format!("/illustrated-{threads}.svg");
        let mut request = options(&path);
        request.config.render.threads = ThreadPolicy::Fixed(threads);
        let report = render_svg_with_fs(
            &mut Illustrated {
                varying_opacity: false,
            },
            request,
            fs.clone(),
        )
        .unwrap();
        assert_eq!(report.scene.time.frames(), 2);
        let bytes = fs.read(Path::new(&path)).unwrap();
        assert_eq!(report.artifact.bytes, bytes.len() as u64);
        let svg = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(svg.matches("<image ").count(), 1);
        let image_at = svg.find("<image ").unwrap();
        let paths: Vec<_> = svg.match_indices("<path ").map(|(at, _)| at).collect();
        assert_eq!(paths.len(), 2);
        assert!(paths[0] < image_at && image_at < paths[1]);
        assert!(svg.contains("opacity=\"0.5\""));
        let decoded = fmn_codec::decode_png(&embedded_png(svg), &Default::default()).unwrap();
        assert_eq!((decoded.width, decoded.height), (4, 4));
        for y in 0..4 {
            for x in 0..4 {
                let expected = (((y + 1) % 2) * 2 + (x + 1) % 2) * 4;
                let actual = (y * 4 + x) * 4;
                assert_eq!(
                    decoded.rgba[actual..actual + 4],
                    PIXELS[expected..expected + 4]
                );
            }
        }
        if let Some(baseline) = &baseline {
            assert_eq!(&bytes, baseline);
        } else {
            baseline = Some(bytes);
        }
    }
}

#[test]
fn native_svg_image_refusals_leave_no_partial_document() {
    let fs = Arc::new(VirtualFs::new());
    for reason in 0..3 {
        let path = format!("/image-refused-{reason}.svg");
        let mut request = options(&path);
        if reason == 1 {
            request.max_output_bytes = 1;
        } else if reason == 2 {
            let mut camera = request.camera_config().unwrap();
            camera.frame.rotate(0.4, [1.0, 0.0, 0.0]).unwrap();
            request.camera = Some(camera);
        }
        let error = render_svg_with_fs(
            &mut Illustrated {
                varying_opacity: reason == 0,
            },
            request,
            fs.clone(),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            SvgRenderError::Projection(_) | SvgRenderError::Export(_)
        ));
        assert!(!fs.exists(Path::new(&path)));
    }
}
