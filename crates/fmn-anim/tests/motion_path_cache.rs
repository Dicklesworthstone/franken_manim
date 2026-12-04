//! Repeated path-following uses the same Chisel law, not a sampled approximation.
#![forbid(unsafe_code)]

use fmn_anim::{
    AnimError, Animation, MoveAlongPath, RateFunc, RationalFrameClock, advance_play,
    finish_open_play, open_play, play_segment, play_segment_with_boundary,
};
use fmn_core::rng::RngRoot;
use fmn_mobject::path_sampling::PathSampler;
use fmn_mobject::record::{RecordBuffer, RecordSchema};
use fmn_mobject::{Mob, Mobject, Placement, Snapshot, Stage, StageError};

const POINTS: [[f64; 3]; 7] = [
    [-3.0, -0.5, 0.0],
    [-2.5, 3.0, 0.5],
    [-1.0, 0.0, 1.0],
    [0.25, -2.5, 1.25],
    [2.0, 1.0, 0.0],
    [4.0, 1.25, -0.5],
    [4.5, 2.0, 2.0],
];

fn setup() -> (Stage, Mob, Mob, MoveAlongPath) {
    let mut stage = Stage::new();
    let path = stage.add(Mobject::from_points(&POINTS));
    let moving = stage.add(Mobject::from_points(&[[0.0; 3]]));
    let mut animation = MoveAlongPath::new(moving, path);
    animation.state_mut().config.rate_func = RateFunc::linear();
    animation.begin(&mut stage).unwrap();
    (stage, path, moving, animation)
}

fn positions(stage: &Stage, mob: Mob) -> Vec<[u64; 3]> {
    stage
        .get_points(mob)
        .unwrap()
        .into_iter()
        .map(|p| p.map(f64::to_bits))
        .collect()
}

fn check(stage: &mut Stage, path: Mob, moving: Mob, animation: &mut MoveAlongPath, alpha: f64) {
    // Independent observation: no MoveAlongPath/cache call in the oracle.
    // Use the same public move_to operation so even translation rounding is
    // compared, rather than silently assuming move_to stores an exact point.
    let rated = animation.state().config.rate_func.eval(alpha);
    let destination = stage.point_from_proportion(path, rated).unwrap();
    let mut expected = stage.snapshot().materialize();
    expected.move_to(moving, destination, [0.0; 3]);
    animation.interpolate(stage, alpha);
    assert_eq!(positions(stage, moving), positions(&expected, moving));
    assert_eq!(positions(stage, path), positions(&expected, path));
}

#[test]
fn static_path_reuses_one_table_without_pinning_views_or_forcing_cow() {
    let (mut stage, path, moving, mut animation) = setup();
    assert_eq!(animation.path_materializations(), 1);
    let storage = stage.get(path).unwrap().buffer.storage_id();
    for sample in 0..1024 {
        check(
            &mut stage,
            path,
            moving,
            &mut animation,
            f64::from(sample) / 1024.0,
        );
    }
    assert_eq!(animation.path_materializations(), 1);
    assert_eq!(stage.get(path).unwrap().buffer.live_view_count(), 0);
    stage
        .get_mut(path)
        .unwrap()
        .buffer
        .write(0, "rgba", &[0.25; 4]);
    assert_eq!(stage.get(path).unwrap().buffer.storage_id(), storage);
    check(&mut stage, path, moving, &mut animation, 0.3);
    assert_eq!(animation.path_materializations(), 1);
    // The old equal-curve approximation would evaluate the first quadratic
    // at local t = 0.9. This independent negative must differ from true length.
    let points = stage.get_points(path).unwrap();
    let t = 0.9;
    let quick: [f64; 3] = std::array::from_fn(|lane| {
        (1.0 - t) * (1.0 - t) * points[0][lane]
            + 2.0 * (1.0 - t) * t * points[1][lane]
            + t * t * points[2][lane]
    });
    assert_ne!(stage.point_from_proportion(path, 0.3).unwrap(), quick);
}

#[test]
fn world_space_placement_edits_refresh_including_nonuniform_scale_and_shear() {
    let (mut stage, path, moving, mut animation) = setup();
    for (index, placement) in [
        Placement::from_translation([1e12, -0.0, -1e10]),
        Placement::new(
            [[0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            [1.5, -2.0, 3.0],
        ),
        Placement::new(
            [[3.0, 0.25, 0.0], [0.0, -0.2, 0.0], [0.3, 0.0, 2.0]],
            [2.0, 4.0, -1.0],
        ),
        Placement::IDENTITY,
    ]
    .into_iter()
    .enumerate()
    {
        stage.set_placement(path, placement).unwrap();
        for alpha in [0.125, 0.3, 0.7, 1.0] {
            check(&mut stage, path, moving, &mut animation, alpha);
        }
        assert_eq!(
            animation.path_materializations(),
            u64::try_from(index).unwrap() + 2
        );
    }
    stage.set_placement(path, Placement::IDENTITY).unwrap();
    check(&mut stage, path, moving, &mut animation, 0.5);
    assert_eq!(animation.path_materializations(), 5);
}

#[test]
fn point_writes_and_locked_field_writes_refresh_the_table() {
    let (mut stage, path, moving, mut animation) = setup();
    for (index, values) in [[3.0, 8.0, 2.0], [-4.0, -5.0, 1.0]].into_iter().enumerate() {
        stage
            .get_mut(path)
            .unwrap()
            .buffer
            .write(1, "point", &values);
        check(&mut stage, path, moving, &mut animation, 0.35);
        assert_eq!(
            animation.path_materializations(),
            u64::try_from(index).unwrap() + 2
        );
        stage.get_mut(path).unwrap().buffer.lock_data(["point"]);
    }
}

#[test]
fn foreign_point_writes_refresh_even_without_revision_changes() {
    let (mut stage, path, moving, mut animation) = setup();
    let view = stage
        .get_mut(path)
        .unwrap()
        .buffer
        .export_field_view("point", true)
        .unwrap();
    let revision = stage.get(path).unwrap().buffer.field_revision("point");
    for point in [[5.0, 9.0, 2.0], [-5.0, -9.0, -2.0]] {
        assert!(view.write_foreign(1, "point", &point));
        assert_eq!(
            stage.get(path).unwrap().buffer.field_revision("point"),
            revision
        );
        let count = animation.path_materializations();
        check(&mut stage, path, moving, &mut animation, 0.4);
        check(&mut stage, path, moving, &mut animation, 0.8);
        assert_eq!(animation.path_materializations(), count + 2);
    }
    drop(view);
    let count = animation.path_materializations();
    check(&mut stage, path, moving, &mut animation, 0.4);
    check(&mut stage, path, moving, &mut animation, 0.8);
    assert_eq!(animation.path_materializations(), count + 1);
}

#[test]
fn unrelated_or_readonly_views_reuse_but_whole_writable_views_refresh() {
    let (mut stage, path, moving, mut animation) = setup();
    let colors = stage
        .get_mut(path)
        .unwrap()
        .buffer
        .export_field_view("rgba", true)
        .unwrap();
    let readonly = stage
        .get_mut(path)
        .unwrap()
        .buffer
        .export_field_view("point", false)
        .unwrap();
    assert!(colors.write_foreign(0, "rgba", &[0.3; 4]));
    check(&mut stage, path, moving, &mut animation, 0.5);
    assert_eq!(animation.path_materializations(), 1);
    drop((colors, readonly));
    check(&mut stage, path, moving, &mut animation, 0.25);
    assert_eq!(animation.path_materializations(), 1);
    let whole = stage.get_mut(path).unwrap().buffer.export_view(true);
    check(&mut stage, path, moving, &mut animation, 0.5);
    check(&mut stage, path, moving, &mut animation, 0.25);
    assert_eq!(animation.path_materializations(), 3);
    drop(whole);
    check(&mut stage, path, moving, &mut animation, 0.5);
    assert_eq!(animation.path_materializations(), 4);
}

#[test]
fn replaced_storage_with_identical_revisions_and_detached_views_is_not_reused() {
    let (mut stage, path, moving, mut animation) = setup();
    let old_view = stage
        .get_mut(path)
        .unwrap()
        .buffer
        .export_field_view("point", true)
        .unwrap();
    stage.set_points(path, &POINTS[..3]).unwrap();
    check(&mut stage, path, moving, &mut animation, 0.4);
    let count = animation.path_materializations();
    assert!(!old_view.is_attached_to(&stage.get(path).unwrap().buffer));
    assert!(old_view.write_foreign(1, "point", &[100.0; 3]));
    check(&mut stage, path, moving, &mut animation, 0.4);
    assert_eq!(animation.path_materializations(), count);
    drop(old_view);
    for index in 1..65_u16 {
        let mut buffer = RecordBuffer::new(RecordSchema::mobject(), 3).unwrap();
        let x = f32::from(index);
        assert!(buffer.write_range(
            "point",
            0,
            &[x, 0.0, 0.0, x + 1.0, 2.0, 0.0, x + 4.0, 0.0, 0.0]
        ));
        stage.get_mut(path).unwrap().buffer = buffer;
        check(&mut stage, path, moving, &mut animation, 0.4);
        assert_eq!(animation.path_materializations(), count + u64::from(index));
    }
}

#[test]
fn clones_start_empty_and_restore_reobserves_the_correct_storage() {
    let (mut stage, path, moving, mut animation) = setup();
    let saved = stage.snapshot();
    let mut cloned = animation.clone();
    assert_eq!(cloned.path_materializations(), 0);
    check(&mut stage, path, moving, &mut cloned, 0.3);
    assert_eq!(cloned.path_materializations(), 1);
    stage.shift(path, [5.0, 2.0, 1.0]);
    check(&mut stage, path, moving, &mut animation, 0.3);
    assert_eq!(animation.path_materializations(), 2);
    stage.restore(&saved);
    check(&mut stage, path, moving, &mut animation, 0.3);
    assert_eq!(animation.path_materializations(), 3);
    // Taking a snapshot remains lazy: the cache neither exports a view nor
    // changes the identity of the shared record storage.
    let restored = stage.snapshot().materialize();
    assert_eq!(
        stage.get(path).unwrap().buffer.storage_id(),
        restored.get(path).unwrap().buffer.storage_id()
    );
}

#[test]
fn malformed_or_deleted_live_path_never_uses_its_cached_points() {
    let (mut stage, path, moving, mut animation) = setup();
    let before = positions(&stage, moving);
    stage.get_mut(path).unwrap().buffer.resize(2).unwrap();
    animation.interpolate(&mut stage, 0.5);
    assert_eq!(positions(&stage, moving), before);
    let failure = animation
        .deferred_error()
        .expect("malformed path refuses its frame");
    assert!(matches!(failure, AnimError::Stage(StageError::Geometry(_))));
    assert!(matches!(
        animation.setup(&mut stage),
        Err(AnimError::Stage(StageError::Geometry(_)))
    ));
    stage.set_points(path, &[]).unwrap();
    animation.interpolate(&mut stage, 0.8);
    assert_eq!(positions(&stage, moving), before);
    assert_eq!(animation.deferred_error(), Some(AnimError::EmptyMobject));
    stage.set_points(path, &POINTS).unwrap();
    animation.interpolate(&mut stage, 0.5);
    assert_eq!(positions(&stage, moving), before);
    assert_eq!(animation.deferred_error(), Some(AnimError::EmptyMobject));
    animation.abort(&mut stage);
    animation.begin(&mut stage).unwrap();
    assert!(animation.deferred_error().is_none());
    check(&mut stage, path, moving, &mut animation, 0.5);
    let before = positions(&stage, moving);
    stage.delete(path).unwrap();
    let replacement = stage.add(Mobject::from_points(&POINTS));
    assert_ne!(replacement, path);
    animation.interpolate(&mut stage, 0.9);
    assert_eq!(positions(&stage, moving), before);
    assert_eq!(
        animation.deferred_error(),
        Some(AnimError::StaleHandle(path))
    );
    assert!(matches!(animation.setup(&mut stage), Err(AnimError::StaleHandle(m)) if m == path));
}

#[test]
fn path_failure_stops_play_before_another_clock_advance_or_capture_in_both_modes() {
    for skip in [false, true] {
        let mut stage = Stage::new();
        let path = stage.add(Mobject::from_points(&POINTS));
        let moving = stage.add(Mobject::from_points(&[[0.0; 3]]));
        let mut animation = MoveAlongPath::new(moving, path);
        animation.state_mut().config.rate_func = RateFunc::linear();
        animation.state_mut().config.suspend_mobject_updating = true;
        let mut animations: Vec<Box<dyn Animation>> = vec![Box::new(animation)];
        let mut clock = RationalFrameClock::new(4).unwrap();
        let rng = RngRoot::from_seed(123);
        let mut captures = 0;
        let mut first_position = None;
        let result = play_segment_with_boundary(
            &mut stage,
            &mut clock,
            &rng,
            &mut animations,
            skip,
            &mut |stage, time| {
                assert_eq!(time.frames(), 1);
                assert!(stage.is_updating_suspended(moving));
                first_position = Some(positions(stage, moving));
                stage.delete(path).unwrap();
            },
            &mut |_| captures += 1,
        );
        assert!(matches!(result, Err(AnimError::StaleHandle(mob)) if mob == path));
        assert_eq!(clock.now().frames(), 1);
        assert_eq!(captures, usize::from(!skip));
        assert_eq!(positions(&stage, moving), first_position.unwrap());
        assert!(!stage.is_updating_suspended(moving));
        assert_eq!(
            animations[0].deferred_error(),
            Some(AnimError::StaleHandle(path))
        );
    }
}

#[test]
fn nonfinite_rates_and_points_refuse_without_poisoning_the_last_valid_position() {
    for nonfinite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let (mut stage, path, moving, mut animation) = setup();
        let before = positions(&stage, moving);
        animation.state_mut().config.rate_func = RateFunc::linear();
        animation.interpolate(&mut stage, nonfinite);
        assert!(matches!(
            animation.deferred_error(),
            Some(AnimError::InvalidPath(_))
        ));
        assert_eq!(positions(&stage, moving), before);
        animation.interpolate(&mut stage, 0.75);
        assert_eq!(positions(&stage, moving), before);
        animation.abort(&mut stage);
        animation.begin(&mut stage).unwrap();
        assert!(animation.deferred_error().is_none());

        let before = positions(&stage, moving);
        stage.set_points(path, &[[nonfinite, 0.0, 0.0]]).unwrap();
        animation.interpolate(&mut stage, 0.5);
        assert!(matches!(
            animation.deferred_error(),
            Some(AnimError::InvalidPath(_))
        ));
        assert_eq!(positions(&stage, moving), before);
    }
}

#[test]
fn exact_rate_lookup_failure_never_moves_to_its_finite_placeholder() {
    use fmn_anim::rate_table::RateSampler;

    let (mut stage, _path, moving, mut animation) = setup();
    let sampler = RateSampler::new(2, Ok);
    let preparing = RateFunc::Preparing(sampler.clone());
    assert_eq!(preparing.eval(0.0), 0.0);
    assert_eq!(preparing.eval(1.0), 1.0);
    animation.state_mut().config.rate_func = sampler.finish().unwrap();
    animation.interpolate(&mut stage, 1.0);
    let before = positions(&stage, moving);
    animation.interpolate(&mut stage, 0.5);
    let failure = animation.deferred_error().unwrap();
    assert!(failure.to_string().contains("unprepared rate input"));
    assert_eq!(positions(&stage, moving), before);
    animation.interpolate(&mut stage, 0.0);
    assert_eq!(animation.deferred_error(), Some(failure));
    assert_eq!(positions(&stage, moving), before);
}

#[test]
fn begin_and_finish_rate_failures_reach_the_driver_without_fabricating_frames() {
    fn fail_at_begin(alpha: f64) -> f64 {
        if alpha == 0.0 { f64::NAN } else { alpha }
    }
    fn fail_at_finish(alpha: f64) -> f64 {
        if alpha == 0.75 { f64::NAN } else { alpha }
    }

    for (rate, failed_at_begin) in [
        (fail_at_begin as fn(f64) -> f64, true),
        (fail_at_finish as fn(f64) -> f64, false),
    ] {
        for skip in [false, true] {
            let mut stage = Stage::new();
            let path = stage.add(Mobject::from_points(&POINTS));
            let moving = stage.add(Mobject::from_points(&[[0.0; 3]]));
            let mut animation = MoveAlongPath::new(moving, path);
            animation.state_mut().config.rate_func = RateFunc::Base(rate);
            animation.state_mut().config.final_alpha_value = 0.75;
            animation.state_mut().config.suspend_mobject_updating = true;
            let mut animations: Vec<Box<dyn Animation>> = vec![Box::new(animation)];
            let mut clock = RationalFrameClock::new(2).unwrap();
            let rng = RngRoot::from_seed(123);
            let mut captures = 0;
            let result = play_segment(
                &mut stage,
                &mut clock,
                &rng,
                &mut animations,
                skip,
                &mut |_| captures += 1,
            );
            assert!(matches!(result, Err(AnimError::InvalidPath(_))));
            let frames = if failed_at_begin { 0 } else { 2 };
            assert_eq!(clock.now().frames(), frames);
            assert_eq!(captures, if skip { 0 } else { frames });
            assert!(!stage.is_updating_suspended(moving));
            if failed_at_begin {
                assert_eq!(positions(&stage, moving), vec![[0.0_f64.to_bits(); 3]]);
            } else {
                // The finish error cannot replace the last valid endpoint
                // with the failed rate's NaN or a previous cached position.
                let point = stage.get_points(moving).unwrap()[0];
                let endpoint = stage.point_from_proportion(path, 1.0).unwrap();
                for axis in 0..3 {
                    assert!((point[axis] - endpoint[axis]).abs() < 1e-12);
                }
            }
        }
    }
}

#[test]
fn deleted_animated_object_reports_its_own_handle() {
    let (mut stage, _path, moving, mut animation) = setup();
    stage.delete(moving).unwrap();
    animation.interpolate(&mut stage, 0.5);
    assert_eq!(
        animation.deferred_error(),
        Some(AnimError::StaleHandle(moving))
    );
}

#[test]
fn finish_and_abort_release_cached_state_and_replay_builds_again() {
    let (mut stage, path, moving, mut animation) = setup();
    animation.finish(&mut stage);
    assert_eq!(animation.path_materializations(), 1);
    stage.shift(path, [2.0, 3.0, 4.0]);
    animation.begin(&mut stage).unwrap();
    assert_eq!(animation.path_materializations(), 2);
    check(&mut stage, path, moving, &mut animation, 0.3);
    animation.abort(&mut stage);
    animation.begin(&mut stage).unwrap();
    assert_eq!(animation.path_materializations(), 3);
    assert_eq!(stage.get(path).unwrap().buffer.live_view_count(), 0);
}

#[test]
fn degenerate_paths_and_overshooting_rates_keep_existing_semantics() {
    let (mut stage, path, moving, mut animation) = setup();
    for points in [
        vec![[2.0, 3.0, 4.0]],
        vec![[2.0, 3.0, 4.0]; 7],
        vec![
            [0.0; 3],
            [0.5, 1.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [5.0, 3.0, 0.0],
            [6.0, 5.0, 0.0],
            [7.0, 3.0, 0.0],
        ],
    ] {
        stage.set_points(path, &points).unwrap();
        for alpha in [-0.25, -0.0, 0.0, 0.3, 0.5, 1.0, 1.5] {
            check(&mut stage, path, moving, &mut animation, alpha);
        }
    }
    assert_eq!(animation.path_materializations(), 4);
    animation.state_mut().config.rate_func = RateFunc::Base(|alpha| 1.5 * alpha - 0.25);
    for alpha in [0.0, 0.3, 0.8, 1.0] {
        check(&mut stage, path, moving, &mut animation, alpha);
    }
    assert_eq!(animation.path_materializations(), 4);
}

#[test]
fn independent_paths_shared_storage_and_become_are_separate_observations() {
    let (mut stage, path, moving, mut animation) = setup();
    let snapshot = stage.snapshot();
    let original = stage.get(path).unwrap().buffer.storage_id();
    // Genuine CoW replacement invalidates even on a style-only change.
    stage
        .get_mut(path)
        .unwrap()
        .buffer
        .write(0, "rgba", &[0.25; 4]);
    assert_ne!(stage.get(path).unwrap().buffer.storage_id(), original);
    check(&mut stage, path, moving, &mut animation, 0.5);
    assert_eq!(animation.path_materializations(), 2);
    let other = stage.add(Mobject::from_points(&POINTS));
    stage.shift(other, [8.0, 2.0, 4.0]);
    stage.become_mobject(path, other, false).unwrap();
    check(&mut stage, path, moving, &mut animation, 0.5);
    assert_eq!(animation.path_materializations(), 3);
    let mut original_stage = snapshot.materialize();
    check(&mut original_stage, path, moving, &mut animation, 0.5);
    assert_eq!(animation.path_materializations(), 4);
}

#[test]
fn nonowning_storage_witness_preserves_cow_and_survives_generation_replacement() {
    let mut buffer = RecordBuffer::new(RecordSchema::mobject(), 3).unwrap();
    let witness = buffer.storage_identity();
    assert!(witness.matches(&buffer));
    assert_eq!(buffer.live_view_count(), 0);
    let id = buffer.storage_id();
    assert!(buffer.write(0, "point", &[1.0, 2.0, 3.0]));
    assert_eq!(buffer.storage_id(), id);
    let snapshot = buffer.snapshot_clone();
    assert_eq!(snapshot.storage_id(), id);
    assert!(buffer.write(0, "point", &[3.0, 2.0, 1.0]));
    assert!(!witness.matches(&buffer));
    assert!(witness.matches(&snapshot));
    drop(snapshot);
    for _ in 0..128 {
        let replacement = RecordBuffer::new(RecordSchema::mobject(), 3).unwrap();
        assert!(!witness.matches(&replacement));
    }
}

#[test]
fn captured_path_motion_has_absolute_geometry_and_survives_source_removal() {
    let mut stage = Stage::new();
    let path = stage.add(Mobject::from_points(&POINTS));
    stage
        .set_placement(
            path,
            Placement::new(
                [[1.25, 0.3, 0.0], [0.0, 0.5, 0.0], [0.0, 0.2, 1.5]],
                [1.5, -2.0, 0.25],
            ),
        )
        .unwrap();
    let mut sampler = PathSampler::default();
    let captured = sampler.observe(&stage, path).unwrap();
    let moving = stage.add(Mobject::new());
    let first = stage.add(Mobject::from_points(&[[-0.2, -0.1, 0.0], [0.6, 0.4, 0.1]]));
    let second = stage.add(Mobject::from_points(&[
        [0.25, 0.5, 0.125],
        [1.5, 0.75, -0.25],
    ]));
    for child in [first, second] {
        stage.attach(moving, child).unwrap();
    }
    stage
        .set_placement(
            second,
            Placement::new(
                [[0.5, 0.125, 0.0], [0.0, 1.5, 0.0], [0.0, 0.0, 2.0]],
                [0.1, -0.4, 0.2],
            ),
        )
        .unwrap();
    let before = stage.snapshot();
    let mut animation = MoveAlongPath::from_observation(moving, captured.clone());
    animation.state_mut().config.rate_func = RateFunc::linear();
    assert_eq!(animation.preflight_mobjects(), vec![moving]);
    stage.shift(path, [100.0; 3]);
    stage.delete(path).unwrap();
    sampler.clear();
    animation.begin(&mut stage).unwrap();
    let style = [0.125, 0.25, 0.75, 0.5];
    stage
        .get_mut(first)
        .unwrap()
        .buffer
        .write(0, "rgba", &style);
    for alpha in [0.0, 0.8, 0.25, 1.0, 0.375, -0.25, 1.5, 0.375] {
        // The oracle positions a fresh authored shape with an ordinary Stage
        // operation, without animation snapshots or interpolation carriers.
        let mut expected = before.materialize();
        expected.move_to(moving, captured.sample(alpha).unwrap(), [0.0; 3]);
        animation.interpolate(&mut stage, alpha);
        assert_eq!(animation.deferred_error(), None);
        for member in [moving, first, second] {
            assert_eq!(positions(&stage, member), positions(&expected, member));
            assert_eq!(
                stage
                    .get(member)
                    .unwrap()
                    .placement()
                    .coefficients()
                    .map(f64::to_bits),
                expected
                    .get(member)
                    .unwrap()
                    .placement()
                    .coefficients()
                    .map(f64::to_bits),
            );
        }
        assert_eq!(
            stage.get(first).unwrap().buffer.read(0, "rgba"),
            Some(style.to_vec())
        );
    }
    assert_eq!(sampler.materializations(), 1);
    assert_eq!(animation.path_materializations(), 0);
    assert_eq!(stage.get(first).unwrap().buffer.live_view_count(), 0);
    animation.finish(&mut stage);
    assert_eq!(animation.deferred_error(), None);
}

#[test]
fn compound_path_motion_spends_time_only_on_drawn_contours() {
    let points = [
        [-3.0, 0.0, 0.0],
        [-2.5, 0.0, 0.0],
        [-2.0, 0.0, 0.0],
        [-2.0, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [2.5, 0.0, 0.0],
        [4.0, 0.0, 0.0],
    ];
    // The one-unit and three-unit contours take 1/4 and 3/4 of the time;
    // the three-unit pen-up gap consumes no frame or length.
    let expected = [-2.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0];
    for captured in [false, true] {
        for skip in [false, true] {
            let mut stage = Stage::new();
            let path = stage.add(Mobject::from_points(&points));
            let moving = stage.add(Mobject::from_points(&[[0.0; 3]]));
            let mut animation = if captured {
                let observation = PathSampler::default().observe(&stage, path).unwrap();
                assert_eq!(observation.total_length(), 4.0);
                stage.delete(path).unwrap();
                MoveAlongPath::from_observation(moving, observation)
            } else {
                MoveAlongPath::new(moving, path)
            };
            animation.state_mut().config.rate_func = RateFunc::linear();
            let mut animations: Vec<Box<dyn Animation>> = vec![Box::new(animation)];
            let mut clock = RationalFrameClock::new(8).unwrap();
            let rng = RngRoot::from_seed(123);
            let mut visited = Vec::new();
            let mut captures = 0;
            play_segment_with_boundary(
                &mut stage,
                &mut clock,
                &rng,
                &mut animations,
                skip,
                &mut |stage, _| visited.push(stage.get_points(moving).unwrap()[0]),
                &mut |_| captures += 1,
            )
            .unwrap();
            assert_eq!(visited.len(), expected.len());
            for (point, x) in visited.into_iter().zip(expected) {
                assert!((point[0] - x).abs() < 1e-12, "{point:?} != {x}");
                assert_eq!([point[1], point[2]], [0.0; 2]);
            }
            assert_eq!(captures, if skip { 0 } else { 8 });
            assert_eq!(clock.now().frames(), 8);
            assert_eq!(stage.get_points(moving).unwrap(), vec![[4.0, 0.0, 0.0]]);
        }
    }
}

#[test]
fn live_path_continuation_preserves_incremental_motion_after_path_edits() {
    let mut direct = Stage::new();
    let path = direct.add(Mobject::from_points(&POINTS));
    let moving = direct.add(Mobject::from_points(&[
        [0.100_000_000_003, -0.7, 0.0],
        [1.300_000_000_007, 0.9, 0.25],
    ]));
    direct.add_to_scene(moving).unwrap();
    let path_handle = direct.snapshot_handle(path).unwrap();
    let moving_handle = direct.snapshot_handle(moving).unwrap();
    let mut animation = MoveAlongPath::new(moving, path);
    animation.state_mut().config.run_time_frames = Some(11);
    animation.state_mut().config.rate_func = RateFunc::linear();
    let mut animations: Vec<Box<dyn Animation>> = vec![Box::new(animation)];
    let rng = RngRoot::from_seed(0x11_7e);
    let mut clock = RationalFrameClock::new(24).unwrap();
    clock.advance_frames(7).unwrap();
    direct.set_time_from_clock(clock.now().to_f64());
    let mut open = open_play(&mut direct, &clock, &mut animations).unwrap();
    advance_play(
        &mut direct,
        &mut clock,
        &rng,
        &mut animations,
        &mut open,
        4,
        &mut |_| {},
    )
    .unwrap();
    let snapshot = direct.snapshot().to_bytes().unwrap();
    let checkpoint =
        fmn_anim::continuation::capture(&direct, &clock, &animations, &open, 4 * 1024 * 1024)
            .unwrap()
            .expect("live native path motion has a durable serial continuation");
    assert_eq!(direct.snapshot().to_bytes().unwrap(), snapshot);
    let mut restored = Stage::new();
    let decoded = Snapshot::from_bytes(&snapshot, &restored).unwrap();
    restored.restore(&decoded.snapshot);
    restored.set_time_from_clock(clock.now().to_f64());
    let (mut resumed, mut resumed_open) =
        fmn_anim::continuation::restore(&restored, &clock, &checkpoint).unwrap();
    let mut resumed_clock = clock;
    assert_eq!(restored.snapshot().to_bytes().unwrap(), snapshot);
    assert_eq!(resumed_open.report().purity, open.report().purity);
    assert!(!resumed_open.report().purity.is_pure());
    assert!(resumed[0].freeze_interpolation().is_none());
    let restored_path = restored
        .resolve_snapshot_handle(path_handle.0, path_handle.1)
        .unwrap();
    let restored_moving = restored
        .resolve_snapshot_handle(moving_handle.0, moving_handle.1)
        .unwrap();
    for frame in 4..11 {
        let shift = [0.031_000_000_007 * f64::from(frame), -0.07, 0.02];
        direct.shift(path, shift);
        restored.shift(restored_path, shift);
        let mut expected = Vec::new();
        let mut actual = Vec::new();
        advance_play(
            &mut direct,
            &mut clock,
            &rng,
            &mut animations,
            &mut open,
            i64::from(frame + 1),
            &mut |packet| expected.push(packet.materialize_stage().snapshot().to_bytes().unwrap()),
        )
        .unwrap();
        advance_play(
            &mut restored,
            &mut resumed_clock,
            &rng,
            &mut resumed,
            &mut resumed_open,
            i64::from(frame + 1),
            &mut |packet| actual.push(packet.materialize_stage().snapshot().to_bytes().unwrap()),
        )
        .unwrap();
        assert_eq!(expected.len(), 1, "frame {frame} must execute");
        assert_eq!(actual, expected, "frame {frame}");
        assert_eq!(
            positions(&restored, restored_moving),
            positions(&direct, moving)
        );
        assert_eq!(resumed_clock.now(), clock.now());
    }
    assert_eq!(clock.now().frames(), 18);
    finish_open_play(&mut direct, &mut animations, open).unwrap();
    finish_open_play(&mut restored, &mut resumed, resumed_open).unwrap();
    assert_eq!(
        restored.snapshot().to_bytes().unwrap(),
        direct.snapshot().to_bytes().unwrap()
    );
}

#[test]
fn live_path_continuation_preserves_failures_without_advancing_or_capturing() {
    for deleted in [false, true] {
        let mut direct = Stage::new();
        let path = direct.add(Mobject::from_points(&POINTS));
        let moving = direct.add(Mobject::from_points(&[[0.0; 3]]));
        direct.add_to_scene(moving).unwrap();
        let path_handle = direct.snapshot_handle(path).unwrap();
        let moving_handle = direct.snapshot_handle(moving).unwrap();
        let mut animation = MoveAlongPath::new(moving, path);
        animation.state_mut().config.run_time_frames = Some(5);
        animation.state_mut().config.rate_func = RateFunc::linear();
        animation.state_mut().config.suspend_mobject_updating = true;
        animation.state_mut().config.remover = true;
        let mut animations: Vec<Box<dyn Animation>> = vec![Box::new(animation)];
        let rng = RngRoot::from_seed(17);
        let mut clock = RationalFrameClock::new(24).unwrap();
        let mut open = open_play(&mut direct, &clock, &mut animations).unwrap();
        advance_play(
            &mut direct,
            &mut clock,
            &rng,
            &mut animations,
            &mut open,
            2,
            &mut |_| {},
        )
        .unwrap();
        let checkpoint =
            fmn_anim::continuation::capture(&direct, &clock, &animations, &open, 4 * 1024 * 1024)
                .unwrap()
                .unwrap();
        let mut restored = Stage::new();
        let decoded =
            Snapshot::from_bytes(&direct.snapshot().to_bytes().unwrap(), &restored).unwrap();
        restored.restore(&decoded.snapshot);
        restored.set_time_from_clock(clock.now().to_f64());
        let (mut resumed, mut resumed_open) =
            fmn_anim::continuation::restore(&restored, &clock, &checkpoint).unwrap();
        let mut resumed_clock = clock;
        let restored_path = restored
            .resolve_snapshot_handle(path_handle.0, path_handle.1)
            .unwrap();
        let restored_moving = restored
            .resolve_snapshot_handle(moving_handle.0, moving_handle.1)
            .unwrap();
        let last_position = positions(&direct, moving);
        for (stage, source) in [(&mut direct, path), (&mut restored, restored_path)] {
            if deleted {
                stage.delete(source).unwrap();
            } else {
                stage.set_points(source, &[]).unwrap();
            }
        }
        let mut captures = 0;
        let expected = advance_play(
            &mut direct,
            &mut clock,
            &rng,
            &mut animations,
            &mut open,
            3,
            &mut |_| captures += 1,
        )
        .unwrap_err();
        let actual = advance_play(
            &mut restored,
            &mut resumed_clock,
            &rng,
            &mut resumed,
            &mut resumed_open,
            3,
            &mut |_| captures += 1,
        )
        .unwrap_err();
        if deleted {
            assert!(matches!(expected, AnimError::StaleHandle(mob) if mob == path));
            assert!(matches!(actual, AnimError::StaleHandle(mob) if mob == restored_path));
        } else {
            assert_eq!(expected, AnimError::EmptyMobject);
            assert_eq!(actual, AnimError::EmptyMobject);
        }
        assert_eq!(captures, 0);
        assert_eq!(clock.now().frames(), 2);
        assert_eq!(resumed_clock.now(), clock.now());
        assert_eq!(positions(&direct, moving), last_position);
        assert_eq!(positions(&restored, restored_moving), last_position);
        let _ = fmn_anim::abort_open_play(&mut direct, &mut animations, open);
        let _ = fmn_anim::abort_open_play(&mut restored, &mut resumed, resumed_open);
        for (stage, output) in [(&direct, moving), (&restored, restored_moving)] {
            assert!(!stage.is_animating(output));
            assert!(!stage.is_updating_suspended(output));
            assert!(
                stage.roots().contains(&output),
                "abort must not apply remover cleanup"
            );
        }
        assert_eq!(
            direct.snapshot().to_bytes().unwrap(),
            restored.snapshot().to_bytes().unwrap()
        );
    }
}
