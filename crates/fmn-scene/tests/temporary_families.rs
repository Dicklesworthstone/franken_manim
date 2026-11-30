//! Consumed native plays own their private interpolation copies; authored
//! objects, borrowed animations, callbacks and captured frames keep theirs.

use std::cell::RefCell;
use std::rc::Rc;

use fmn_anim::{
    AnimConfig, AnimError, AnimState, Animation, AnimationSignature, FramePacket, RateFunc,
    RationalFrameClock, Succession, Transform, play_segment,
};
use fmn_core::color::Srgb;
use fmn_core::rate::{self, CatalogRate};
use fmn_core::rng::RngRoot;
use fmn_mobject::{Mob, Mobject, Stage};
use fmn_render::{
    EngineIdentity, FrameConfig, RetainedFrameRenderer, RetainedFrameRendererConfig, ScreenMap,
    Tiling, Viewport,
};
use fmn_scene::{
    CaptureReason, IntegrationError, LifecycleEvent, LifecyclePhase, NullSceneSink, PlayOverrides,
    RuntimeConfig, Scene, SceneError, SceneSink,
};

fn scene() -> Scene {
    Scene::new(
        RuntimeConfig {
            fps: 8,
            ..RuntimeConfig::default()
        },
        29,
    )
    .unwrap()
}

fn point(x: f64) -> Mobject {
    Mobject::from_points(&[[x, 0.0, 0.0]])
}

fn family(x: f64) -> Mobject {
    Mobject::group(vec![point(x - 1.0), point(x + 1.0)])
}

fn transform(source: Mob, target: Mob) -> Transform {
    Transform::new(source, target).with_config(AnimConfig {
        run_time: 0.25,
        rate_func: RateFunc::linear(),
        ..AnimConfig::default()
    })
}

#[derive(Default)]
struct Captures {
    packets: Vec<FramePacket>,
}

impl SceneSink for Captures {
    fn capture(&mut self, _: CaptureReason, packet: FramePacket) -> Result<(), IntegrationError> {
        self.packets.push(packet);
        Ok(())
    }
}

#[test]
fn repeated_consumed_plays_keep_live_storage_bounded_and_frozen_frames_independent() {
    let mut scene = scene();
    let source = scene.stage_mut().add(family(0.0));
    let left = scene.stage_mut().add(family(-3.0));
    let right = scene.stage_mut().add(family(3.0));
    scene.add(&[source]).unwrap();
    let baseline = scene.stage().live_entry_count();
    let mut captures = Captures::default();
    scene
        .play(
            vec![Box::new(transform(source, right))],
            PlayOverrides::default(),
            &mut captures,
        )
        .unwrap();
    let frozen = captures.packets.pop().unwrap();
    let frozen_entries = frozen.materialize_stage().live_entry_count();
    assert!(
        frozen_entries > baseline,
        "capture includes prepared copies"
    );
    assert_eq!(scene.stage().live_entry_count(), baseline);

    for index in 0..128 {
        let target = if index % 2 == 0 { left } else { right };
        let report = scene
            .play(
                vec![Box::new(transform(source, target))],
                PlayOverrides::default(),
                &mut NullSceneSink,
            )
            .unwrap()
            .unwrap();
        assert_eq!(report.n_frames, 2);
        assert_eq!(scene.stage().live_entry_count(), baseline, "play {index}");
        assert_eq!(
            scene.stage().get_center(source),
            scene.stage().get_center(target)
        );
        assert_eq!(scene.stage().get_center(left), [-3.0, 0.0, 0.0]);
        assert_eq!(scene.stage().get_center(right), [3.0, 0.0, 0.0]);
        assert_eq!(scene.stage().family(source).len(), 3);
    }
    assert_eq!(scene.play_count(), 129);
    assert_eq!(scene.time().frames(), 258);
    scene.stage_mut().shift(source, [7.0, 0.0, 0.0]);
    let restored = frozen.materialize_stage();
    assert_eq!(restored.live_entry_count(), frozen_entries);
    assert_eq!(restored.get_center(source), [3.0, 0.0, 0.0]);
    assert_eq!(restored.family(source).len(), 3);
}

#[test]
fn retained_frames_render_identically_to_borrowed_play_after_copy_slots_are_reused() {
    fn triangle(stage: &mut Stage, x: f64) -> Mob {
        let mob = stage.add(Mobject::vector_from_points(&[
            [-0.5, -0.5, 0.0],
            [0.0, -0.5, 0.0],
            [0.5, -0.5, 0.0],
            [0.25, 0.0, 0.0],
            [0.0, 0.5, 0.0],
            [-0.25, 0.0, 0.0],
            [-0.5, -0.5, 0.0],
        ]));
        let entry = stage.get_mut(mob).unwrap();
        entry
            .buffer
            .write_range("fill_rgba", 0, &[1.0, 0.25, 0.5, 1.0].repeat(7));
        entry.buffer.write_range("stroke_width", 0, &[0.0; 7]);
        stage.shift(mob, [x, 0.0, 0.0]);
        mob
    }

    fn renderer(threads: usize) -> RetainedFrameRenderer {
        RetainedFrameRenderer::new(RetainedFrameRendererConfig {
            frame: FrameConfig::new(
                Viewport {
                    width: 64,
                    height: 48,
                },
                ScreenMap::y_up(12.0, [32.0, 24.0]),
                Srgb::from_rgb8(0, 0, 0).to_linear(1.0),
            ),
            tiling: Tiling {
                macro_tile: 32,
                fine_tile: 8,
            },
            engine: EngineIdentity::certified(),
            threads,
        })
        .unwrap()
    }

    let mut scene = scene();
    let source = triangle(scene.stage_mut(), 0.0);
    let left = triangle(scene.stage_mut(), -1.5);
    let right = triangle(scene.stage_mut(), 1.5);
    scene.add(&[source]).unwrap();
    let baseline = scene.stage().live_entry_count();
    let mut oracle = scene.stage().snapshot().materialize();
    let mut clock = RationalFrameClock::new(8).unwrap();
    let rng = RngRoot::from_seed(29);
    let mut expected = Vec::new();
    let mut actual = Captures::default();
    for index in 0..8 {
        let target = if index % 2 == 0 { right } else { left };
        let mut borrowed: Vec<Box<dyn Animation>> = vec![Box::new(transform(source, target))];
        play_segment(
            &mut oracle,
            &mut clock,
            &rng,
            &mut borrowed,
            false,
            &mut |packet| expected.push(packet),
        )
        .unwrap();
        scene
            .play(
                vec![Box::new(transform(source, target))],
                PlayOverrides::default(),
                &mut actual,
            )
            .unwrap();
        assert_eq!(scene.stage().live_entry_count(), baseline);
    }

    // Evaluate old frozen captures only after every consumed play has
    // reclaimed and reused its private slots. The borrowed driver keeps its
    // original copy lifetime and provides the pixel and timing oracle.
    assert_eq!(actual.packets.len(), 16);
    assert_eq!(actual.packets.len(), expected.len());
    assert!(oracle.live_entry_count() > baseline);
    let mut actual_renderer = renderer(2);
    let mut expected_renderer = renderer(1);
    let mut images = Vec::new();
    for (actual, expected) in actual.packets.iter().zip(&expected) {
        assert_eq!(actual.metadata(), expected.metadata());
        actual_renderer
            .render(&actual.materialize_stage(), 0)
            .unwrap();
        expected_renderer
            .render(&expected.materialize_stage(), 0)
            .unwrap();
        let pixels = actual_renderer.frame().plane(0);
        assert_eq!(pixels, expected_renderer.frame().plane(0));
        images.push(pixels.to_vec());
    }
    assert!(images.windows(2).any(|pair| pair[0] != pair[1]));
}

#[test]
fn alignment_children_transferred_to_the_source_survive_scope_release() {
    let mut scene = scene();
    let source = scene.stage_mut().add(Mobject::group(vec![point(0.0)]));
    let target = scene
        .stage_mut()
        .add(Mobject::group(vec![point(1.0), point(2.0), point(3.0)]));
    scene.add(&[source]).unwrap();
    scene
        .play(
            vec![Box::new(transform(source, target))],
            PlayOverrides::default(),
            &mut NullSceneSink,
        )
        .unwrap();
    let source_family = scene.stage().family(source);
    let target_family = scene.stage().family(target);
    assert_eq!(source_family.len(), 4);
    assert_eq!(target_family.len(), 4);
    assert_eq!(scene.stage().live_entry_count(), 8);
    for (&source, &target) in source_family.iter().zip(&target_family) {
        assert!(scene.stage().contains(source));
        assert!(scene.stage().contains(target));
        assert_eq!(
            scene.stage().get_center(source),
            scene.stage().get_center(target)
        );
    }
}

#[test]
fn skipped_and_zero_frame_plays_release_copies_without_changing_the_lifecycle() {
    for skipping in [false, true] {
        for frames in [0, 2] {
            let mut scene = Scene::new(
                RuntimeConfig {
                    fps: 8,
                    skip_animations: skipping,
                    preview_while_skipping: false,
                    ..RuntimeConfig::default()
                },
                29,
            )
            .unwrap();
            let source = scene.stage_mut().add(family(0.0));
            let target = scene.stage_mut().add(family(3.0));
            scene.add(&[source]).unwrap();
            let baseline = scene.stage().live_entry_count();
            let mut captures = Captures::default();
            for _ in 0..8 {
                let report = scene
                    .play(
                        vec![Box::new(transform(source, target))],
                        PlayOverrides {
                            run_time_frames: Some(frames),
                            ..PlayOverrides::default()
                        },
                        &mut captures,
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(report.n_frames, i64::try_from(frames).unwrap());
                assert_eq!(scene.stage().live_entry_count(), baseline);
                assert_eq!(scene.stage().get_center(source), [3.0, 0.0, 0.0]);
                assert!(!scene.stage().is_animating(source));
                assert!(!scene.stage().is_updating_suspended(source));
            }
            assert_eq!(scene.play_count(), 8);
            assert_eq!(scene.time().frames(), i64::try_from(8 * frames).unwrap());
            assert_eq!(
                captures.packets.len(),
                if skipping {
                    0
                } else {
                    usize::try_from(8 * frames).unwrap()
                }
            );
        }
    }
}

#[test]
fn native_begin_failure_rolls_back_copies_before_a_successful_retry() {
    let mut scene = scene();
    let source = scene.stage_mut().add(family(0.0));
    let second = scene.stage_mut().add(family(1.0));
    let target = scene.stage_mut().add(family(3.0));
    scene.add(&[source, second]).unwrap();
    let baseline = scene.stage().live_entry_count();
    let roots = scene.stage().roots().to_vec();
    let animations: Vec<Box<dyn Animation>> = vec![
        Box::new(transform(source, target)),
        Box::new(transform(second, target).with_path_arc(f64::NAN, [0.0, 0.0, 1.0])),
    ];
    assert!(fmn_anim::continuation::temporary_families_supported(
        scene.stage(),
        &animations
    ));
    let mut captures = Captures::default();
    let error = scene
        .play(animations, PlayOverrides::default(), &mut captures)
        .unwrap_err();
    assert!(matches!(
        error,
        SceneError::Animation(AnimError::InvalidPath(_))
    ));
    assert!(captures.packets.is_empty());
    assert_eq!(scene.stage().live_entry_count(), baseline);
    assert_eq!(scene.stage().roots(), roots);
    assert_eq!(scene.stage().get_center(source), [0.0, 0.0, 0.0]);
    assert_eq!(scene.stage().get_center(second), [1.0, 0.0, 0.0]);
    assert_eq!(scene.time().frames(), 0);
    assert_eq!(scene.play_count(), 0);
    assert!(!scene.stage().is_animating(source));
    assert!(!scene.stage().is_animating(second));

    let retained = scene.stage_mut().add(point(9.0));
    scene
        .play(
            vec![Box::new(transform(source, target))],
            PlayOverrides::default(),
            &mut NullSceneSink,
        )
        .unwrap();
    assert_eq!(scene.stage().live_entry_count(), baseline + 1);
    assert_eq!(scene.stage().get_center(retained), [9.0, 0.0, 0.0]);
    assert_eq!(scene.time().frames(), 2);
    assert_eq!(scene.play_count(), 1);
}

#[test]
fn reversing_succession_keeps_finished_member_inputs_until_the_outer_play_finishes() {
    let mut scene = scene();
    let source = scene.stage_mut().add(point(0.0));
    let middle = scene.stage_mut().add(point(2.0));
    let target = scene.stage_mut().add(point(4.0));
    scene.add(&[source]).unwrap();
    let mut first = transform(source, middle);
    first.state_mut().config.run_time = 1.0;
    let mut second = transform(source, target);
    second.state_mut().config.run_time = 1.0;
    let succession = Succession::new(scene.stage_mut(), vec![Box::new(first), Box::new(second)])
        .unwrap()
        .with_rate_func(RateFunc::Catalog(CatalogRate::ThereAndBack));
    let baseline = scene.stage().live_entry_count();
    let mut captures = Captures::default();
    let report = scene
        .play(
            vec![Box::new(succession)],
            PlayOverrides::default(),
            &mut captures,
        )
        .unwrap()
        .unwrap();
    assert_eq!(report.n_frames, 16);
    assert_eq!(captures.packets.len(), 16);
    for packet in &captures.packets {
        let progress = rate::there_and_back(packet.segment_frame() as f64 / 16.0);
        let expected = 4.0 * progress;
        let actual = packet.materialize_stage().get_center(source)[0];
        assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
    }
    assert_eq!(scene.stage().live_entry_count(), baseline);
    assert!(scene.stage().contains(middle));
    assert!(scene.stage().contains(target));
}

struct ObservedAnimation {
    state: AnimState,
    observed: Rc<RefCell<Option<Mob>>>,
}

impl Animation for ObservedAnimation {
    fn state(&self) -> &AnimState {
        &self.state
    }

    fn state_mut(&mut self) -> &mut AnimState {
        &mut self.state
    }

    fn effect_signature(&self) -> AnimationSignature {
        // An extension's declaration does not prove its copy handles private.
        AnimationSignature::Pure
    }

    fn interpolate_submobject(&mut self, _: &mut Stage, _: &[Mob], _: f64) {}

    fn after_begin(&mut self, _: &mut Stage) {
        *self.observed.borrow_mut() = self.state.starting_mobject();
    }
}

#[test]
fn unknown_animation_and_updater_callbacks_keep_their_observed_copy_handles() {
    let mut scene = scene();
    let source = scene.stage_mut().add(point(0.0));
    scene.add(&[source]).unwrap();
    let observed = Rc::new(RefCell::new(None));
    scene
        .play(
            vec![Box::new(ObservedAnimation {
                state: AnimState::new(source, AnimConfig::default()),
                observed: Rc::clone(&observed),
            })],
            PlayOverrides::default(),
            &mut NullSceneSink,
        )
        .unwrap();
    let copy = observed
        .borrow()
        .expect("extension observed its starting copy");
    assert_ne!(copy, source);
    assert!(scene.stage().contains(copy));

    let target = scene.stage_mut().add(point(3.0));
    let updater_handles = Rc::new(RefCell::new(Vec::new()));
    let recorded = Rc::clone(&updater_handles);
    scene
        .stage_mut()
        .add_updater(source, move |_, me| recorded.borrow_mut().push(me), false)
        .unwrap();
    scene
        .play(
            vec![Box::new(transform(source, target))],
            PlayOverrides::default(),
            &mut NullSceneSink,
        )
        .unwrap();
    let observed_copy = updater_handles
        .borrow()
        .iter()
        .copied()
        .find(|&mob| mob != source)
        .expect("animation-owned copy ran its shared updater");
    assert!(scene.stage().contains(observed_copy));
}

#[test]
fn borrowed_and_host_stepped_lifecycles_keep_prepared_state() {
    let mut scene = scene();
    let source = scene.stage_mut().add(point(0.0));
    let target = scene.stage_mut().add(point(3.0));
    scene.add(&[source]).unwrap();
    let mut animation = transform(source, target);
    animation.begin(scene.stage_mut()).unwrap();
    let starting = animation.state().starting_mobject().unwrap();
    let endpoint = animation.target_copy().unwrap();
    animation.finish(scene.stage_mut());
    assert!(scene.stage().contains(starting));
    assert!(scene.stage().contains(endpoint));
    animation.interpolate(scene.stage_mut(), 0.5);
    assert_eq!(scene.stage().get_center(source), [1.5, 0.0, 0.0]);

    let play = scene
        .begin_stepped_play(
            vec![Box::new(transform(source, target))],
            PlayOverrides::default(),
            &mut NullSceneSink,
        )
        .unwrap()
        .unwrap();
    let begun_entries = scene.stage().live_entry_count();
    scene.finish_stepped_play(play, &mut NullSceneSink).unwrap();
    assert_eq!(scene.stage().live_entry_count(), begun_entries);
}

#[derive(Clone, Copy)]
enum Failure {
    Capture,
    FinishEvent,
    PostEvent,
    Panic,
}

struct FailingSink(Failure);

impl SceneSink for FailingSink {
    fn event(&mut self, event: LifecycleEvent) -> Result<(), IntegrationError> {
        if matches!(
            (self.0, event.phase),
            (Failure::FinishEvent, LifecyclePhase::FinishSegment)
                | (Failure::PostEvent, LifecyclePhase::PostPlay)
        ) {
            return Err(IntegrationError::new("temporary-test", "event failure"));
        }
        Ok(())
    }

    fn capture(&mut self, _: CaptureReason, _: FramePacket) -> Result<(), IntegrationError> {
        match self.0 {
            Failure::Capture => Err(IntegrationError::new("temporary-test", "capture failure")),
            Failure::Panic => panic!("original sink panic"),
            Failure::FinishEvent | Failure::PostEvent => Ok(()),
        }
    }
}

#[test]
fn consumed_play_releases_private_copies_on_sink_errors_and_preserves_the_original_panic() {
    for failure in [
        Failure::Capture,
        Failure::FinishEvent,
        Failure::PostEvent,
        Failure::Panic,
    ] {
        let mut scene = scene();
        let source = scene.stage_mut().add(family(0.0));
        let target = scene.stage_mut().add(family(3.0));
        scene.add(&[source]).unwrap();
        let baseline = scene.stage().live_entry_count();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            scene.play(
                vec![Box::new(transform(source, target))],
                PlayOverrides::default(),
                &mut FailingSink(failure),
            )
        }));
        if matches!(failure, Failure::Panic) {
            let payload = outcome.expect_err("sink panic must propagate");
            assert_eq!(payload.downcast_ref::<&str>(), Some(&"original sink panic"));
        } else {
            let error = outcome.unwrap().unwrap_err();
            assert!(
                matches!(&error, SceneError::Integration(error) if error.point() == "temporary-test")
            );
            assert_eq!(scene.play_count(), 1);
            assert_eq!(scene.time().frames(), 2);
            assert!(!scene.stage().is_animating(source));
        }
        assert_eq!(scene.stage().live_entry_count(), baseline);
        assert!(scene.stage().contains(source));
        assert!(scene.stage().contains(target));
    }
}
