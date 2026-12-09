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
