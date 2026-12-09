//! Retain the native scene's actual captures, then inspect their frozen pixels.
use fmn_anim::FramePacket;
use fmn_library::GifPlayback;
use fmn_scene::{CaptureReason, IntegrationError, PlayOverrides, RuntimeConfig, Scene, SceneSink};

#[derive(Default)]
struct Captures(Vec<FramePacket>);

impl SceneSink for Captures {
    fn capture(&mut self, _: CaptureReason, packet: FramePacket) -> Result<(), IntegrationError> {
        self.0.push(packet);
        Ok(())
    }
}

#[test]
fn native_play_captures_each_encoded_hold_after_the_source_is_dropped() {
    let colors = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
    let mut scene = Scene::new(
        RuntimeConfig {
            fps: 100,
            ..RuntimeConfig::default()
        },
        0,
    )
    .unwrap();
    let (image, animation) = {
        let data: Vec<&[u8]> = colors.iter().map(<[u8; 4]>::as_slice).collect();
        let bytes = fmn_codec::gif::encode_gif(1, 1, &data, (30, 1), true).unwrap();
        let clip = GifPlayback::from_bytes(&bytes)
            .unwrap()
            .with_cycles(2)
            .unwrap();
        let image = scene.add_mobject(clip.first_image()).unwrap();
        (image, clip.play_on(scene.stage(), image).unwrap())
    };
    let mut captures = Captures::default();
    scene
        .play(
            vec![Box::new(animation)],
            PlayOverrides::default(),
            &mut captures,
        )
        .unwrap();
    assert_eq!(captures.0.len(), 20);
    for (i, packet) in captures.0.iter().enumerate() {
        let stage = packet.materialize_stage();
        let row = stage.get(image).unwrap().image_resource().unwrap();
        let index = match (i + 1) % 10 {
            0 if i + 1 == captures.0.len() => 2,
            0..=2 => 0,
            3..=6 => 1,
            _ => 2,
        };
        assert_eq!(row.pixels(), colors[index], "captured frame {i}");
    }
    assert_eq!(
        scene
            .stage()
            .get(image)
            .unwrap()
            .image_resource()
            .unwrap()
            .pixels(),
        colors[2]
    );
}

#[test]
fn random_access_obeys_scene_grid_boundaries_and_shares_composited_pixels() {
    use fmn_anim::{ClockError, RationalTime};
    use std::sync::Arc;

    let colors = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
    let data: Vec<&[u8]> = colors.iter().map(<[u8; 4]>::as_slice).collect();
    let bytes = fmn_codec::gif::encode_gif(1, 1, &data, (30, 1), true).unwrap();
    let clip = GifPlayback::from_bytes(&bytes)
        .unwrap()
        .with_cycles(2)
        .unwrap();
    assert_eq!(clip.frame_count(), 3);
    assert!(clip.frame(3).is_none());
    // The frame holds are 3, 4 and 3 centiseconds. Seek across a second
    // pass, then backwards across fractional centisecond boundaries.
    for (frames, fps, index) in [
        (10, 100, 0),
        (19, 100, 2),
        (20, 100, 2),
        (3, 101, 0),
        (4, 101, 1),
        (7, 100, 2),
        (i64::MAX, u32::MAX, 2),
        (0, 100, 0),
    ] {
        let sampled = clip.resource_at(RationalTime::zero(fps) + frames).unwrap();
        assert_eq!(sampled.pixels(), colors[index]);
        assert!(Arc::ptr_eq(
            &sampled.shared_pixels(),
            &clip.frame(index).unwrap().shared_pixels()
        ));
    }
    assert!(matches!(
        clip.resource_at(RationalTime::zero(0)),
        Err(ClockError::ZeroFps)
    ));
    assert!(matches!(
        clip.resource_at(RationalTime::zero(30) + -1),
        Err(ClockError::NegativeFrameAdvance)
    ));

    let mut immediate = bytes;
    let offset = immediate
        .windows(3)
        .position(|part| part == [0x21, 0xf9, 4])
        .unwrap();
    immediate[offset + 4..offset + 6].copy_from_slice(&[0, 0]);
    let clip = GifPlayback::from_bytes(&immediate).unwrap();
    assert_eq!(
        clip.resource_at(RationalTime::zero(100)).unwrap().pixels(),
        colors[0]
    );
    assert_eq!(
        clip.resource_at(RationalTime::zero(100) + 1)
            .unwrap()
            .pixels(),
        colors[1]
    );
}

#[test]
fn bounded_file_clip_renders_sampled_textures_on_one_transformed_quad() {
    use fmn::prelude::*;
    use fmn_platform::fs::{FileSystem, VirtualFs};
    use std::{path::Path, sync::Arc};

    struct Sampled(GifPlayback);
    impl SceneConstruct for Sampled {
        fn construct(&mut self, stage: &mut Stage<'_>) -> fmn::Result<()> {
            let image = stage.add(self.0.first_image().with_height(1.0))?;
            stage.shift(image, [1.0, 0.0, 0.0]);
            for frame in 0..4 {
                let pixels = self.0.resource_at(RationalTime::zero(100) + frame).unwrap();
                stage.set_image_resource(image, Some(pixels.clone()))?;
                stage.wait_frames(1)?;
            }
            Ok(())
        }
    }

    let fs = Arc::new(VirtualFs::new());
    let colors = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
    let data: Vec<&[u8]> = colors.iter().map(<[u8; 4]>::as_slice).collect();
    let bytes = fmn_codec::gif::encode_gif(1, 1, &data, (100, 1), false).unwrap();
    let loader = ImageLoader::new(ImageLoadOptions {
        determinism: DeterminismMode::Certified,
        ..ImageLoadOptions::default()
    })
    .unwrap();
    let mut image_policy = ImageLoadOptions::default();
    image_policy.limits.max_input_bytes = bytes.len() as u64 - 1;
    let strict_loader = ImageLoader::new(image_policy).unwrap();
    fs.insert("/clip.data", bytes);
    assert!(matches!(
        strict_loader.load_gif_animation_with_fs(
            "/clip.data",
            GifPlaybackLimits::default(),
            fs.as_ref()
        ),
        Err(ImageLoadError::Read(_))
    ));
    for (limits, expected) in [
        (
            GifPlaybackLimits {
                max_frames: 2,
                ..GifPlaybackLimits::default()
            },
            fmn_codec::GifDecodeError::FrameLimit,
        ),
        (
            GifPlaybackLimits {
                max_total_pixels: 2,
                ..GifPlaybackLimits::default()
            },
            fmn_codec::GifDecodeError::PixelLimit,
        ),
    ] {
        assert!(matches!(
            loader.load_gif_animation_with_fs("/clip.data", limits, fs.as_ref()),
            Err(ImageLoadError::Decode(ImageDecodeError::NativeGif(ref error))) if *error == expected
        ));
    }
    let clip = loader
        .load_gif_animation_with_fs("/clip.data", GifPlaybackLimits::default(), fs.as_ref())
        .unwrap();
    fs.insert("/clip.data", b"changed after preparation".to_vec());

    let mut options = RenderOptions::with_format("/pictures", RenderFormat::PngSequence).unwrap();
    options.config.camera.resolution = (96, 64);
    options.config.camera.fps = 100;
    options.config.camera.background_color = "#000000".into();
    options.config.sizes.frame_height = 4.0;
    options.config.determinism.mode = DeterminismMode::Certified;
    options.config.render.threads = ThreadPolicy::Fixed(1);
    options.typeset_cache = false;
    options.camera = Some(options.camera_config().unwrap());
    let report = render_with_fs(&mut Sampled(clip), options, fs.clone()).unwrap();
    assert_eq!(report.artifact.frame_count, 4);
    for (frame, color) in [colors[0], colors[1], colors[2], colors[2]]
        .iter()
        .enumerate()
    {
        let png = fs
            .read(&Path::new("/pictures").join(format!("frame_{frame:06}.png")))
            .unwrap();
        let picture = fmn_codec::decode_png(&png, &fmn_codec::PngLimits::default()).unwrap();
        let pixel = |x: usize| &picture.rgba[(32 * 96 + x) * 4..(32 * 96 + x + 1) * 4];
        assert_eq!(pixel(64), color, "frame {frame}");
        assert_eq!(pixel(48), [0, 0, 0, 255], "quad moved on frame {frame}");
    }
}
