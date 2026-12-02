//! Transform-mechanism semantics (fm-cye slice B, §9.4): path formulas
//! from utils/paths.py, the lerp core from mobject.py:1810, the
//! begin/lock/finish/unlock order from transform.py, and the first zoo
//! parameterizations.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use fmn_anim::animation::Animation;
use fmn_anim::{
    AnimConfig, AnimError, ApplyMethod, MethodAnimation, PathFunc, RateFunc, StartPrep, Transform,
    classify_play,
};
use fmn_mobject::record::{RecordBuffer, RecordSchema};
use fmn_mobject::{Mob, Mobject, Placement, Stage};

fn vmob(stage: &mut Stage, points: &[[f64; 3]], rgba: [f32; 4]) -> Mob {
    let mob = stage.add(Mobject::new());
    let entry = stage.get_mut(mob).unwrap();
    entry.buffer = RecordBuffer::new(RecordSchema::vmobject(), points.len()).unwrap();
    #[allow(clippy::cast_possible_truncation)]
    let flat: Vec<f32> = points
        .iter()
        .flat_map(|p| p.iter().map(|v| *v as f32))
        .collect();
    entry.buffer.write_range("point", 0, &flat);
    let fill: Vec<f32> = rgba
        .iter()
        .copied()
        .cycle()
        .take(points.len() * 4)
        .collect();
    entry.buffer.write_range("fill_rgba", 0, &fill);
    mob
}

fn points_of(stage: &Stage, mob: Mob) -> Vec<f32> {
    #[allow(clippy::cast_possible_truncation)]
    stage
        .get_points(mob)
        .unwrap()
        .into_iter()
        .flat_map(|point| point.map(|component| component as f32))
        .collect()
}

// ------------------------------------------------------------- path funcs

#[test]
fn straight_path_is_plain_lerp() {
    let p = PathFunc::Straight.eval([0.0, 0.0, 0.0], [2.0, 4.0, 6.0], 0.25);
    assert_eq!(p, [0.5, 1.0, 1.5]);
}

#[test]
fn arc_below_threshold_collapses_to_straight() {
    assert_eq!(
        PathFunc::from_path_arc(0.009, [0.0, 0.0, 1.0]),
        PathFunc::Straight
    );
}

#[test]
fn arc_path_endpoints_and_semicircle_midpoint() {
    let arc = PathFunc::from_path_arc(std::f64::consts::PI, [0.0, 0.0, 1.0]);
    let start = [1.0, 0.0, 0.0];
    let end = [-1.0, 0.0, 0.0];
    let at = |alpha: f64| arc.eval(start, end, alpha);
    for (p, expect) in [(at(0.0), start), (at(1.0), end)] {
        for k in 0..3 {
            assert!((p[k] - expect[k]).abs() < 1e-9, "endpoint exact");
        }
    }
    // A π arc about OUT bulges through (0, 1, 0): the semicircle midpoint.
    let mid = at(0.5);
    assert!((mid[0]).abs() < 1e-9 && (mid[1] - 1.0).abs() < 1e-9);
}

#[test]
fn zero_axis_defaults_to_out() {
    let arc = PathFunc::Arc {
        angle: std::f64::consts::PI,
        axis: [0.0, 0.0, 0.0],
    };
    let mid = arc.eval([1.0, 0.0, 0.0], [-1.0, 0.0, 0.0], 0.5);
    assert!((mid[1] - 1.0).abs() < 1e-9, "OUT fallback");
}

// -------------------------------------------------------------- Transform

#[test]
fn transform_aligns_and_lands_on_target() {
    let mut stage = Stage::new();
    // Different point counts force real alignment.
    let a = vmob(
        &mut stage,
        &[[0.0; 3], [1.0, 1.0, 0.0], [2.0, 0.0, 0.0]],
        [1.0, 0.0, 0.0, 1.0],
    );
    let b = vmob(
        &mut stage,
        &[
            [0.0, 5.0, 0.0],
            [1.0, 6.0, 0.0],
            [2.0, 5.0, 0.0],
            [3.0, 4.0, 0.0],
            [4.0, 5.0, 0.0],
        ],
        [0.0, 0.0, 1.0, 1.0],
    );
    let mut t = Transform::new(a, b);
    t.begin(&mut stage).unwrap();
    let target_copy = t.target_copy().unwrap();
    assert_ne!(target_copy, b, "unaligned target is copied, not mutated");
    assert!(
        stage.is_aligned_with(a, target_copy),
        "setup aligned the pair"
    );
    t.interpolate(&mut stage, 1.0);
    t.finish(&mut stage);
    assert_eq!(
        points_of(&stage, a),
        points_of(&stage, target_copy),
        "alpha 1 lands exactly on the aligned target"
    );
    let fill = stage
        .get(a)
        .unwrap()
        .buffer
        .read_column("fill_rgba")
        .unwrap();
    assert!(
        fill.chunks(4).all(|c| c[2] == 1.0 && c[0] == 0.0),
        "non-point fields lerped to the target's values"
    );
}

#[test]
fn aligned_target_is_shared_not_copied() {
    let mut stage = Stage::new();
    let pts = [[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
    let a = vmob(&mut stage, &pts, [1.0, 0.0, 0.0, 1.0]);
    let b = vmob(&mut stage, &pts, [0.0, 1.0, 0.0, 1.0]);
    let mut t = Transform::new(a, b);
    t.begin(&mut stage).unwrap();
    assert_eq!(
        t.target_copy(),
        Some(b),
        "is_aligned_with pair shares the target (transform.py:60)"
    );
}

#[test]
fn transform_interpolates_native_tracker_payloads() {
    let mut stage = Stage::new();

    let plain = stage.add_value_tracker(1.0);
    let plain_target = stage.add_value_tracker(5.0);
    let mut plain_transform = Transform::new(plain, plain_target).with_config(AnimConfig {
        rate_func: RateFunc::linear(),
        ..AnimConfig::default()
    });
    plain_transform.begin(&mut stage).unwrap();
    plain_transform.interpolate(&mut stage, 0.25);
    assert_eq!(stage.tracker_value(plain), Some(2.0));
    plain_transform.finish(&mut stage);
    assert_eq!(stage.tracker_value(plain), Some(5.0));

    let exponential = stage.add_exponential_value_tracker(4.0);
    let exponential_target = stage.add_exponential_value_tracker(16.0);
    let mut exponential_transform =
        Transform::new(exponential, exponential_target).with_config(AnimConfig {
            rate_func: RateFunc::linear(),
            ..AnimConfig::default()
        });
    exponential_transform.begin(&mut stage).unwrap();
    exponential_transform.interpolate(&mut stage, 0.5);
    assert!(
        (stage.tracker_value(exponential).unwrap() - 8.0).abs() < 1e-12,
        "logarithmic lanes make the decoded midpoint geometric"
    );
    exponential_transform.finish(&mut stage);

    let complex = stage.add_complex_value_tracker(1.0, -2.0);
    let complex_target = stage.add_complex_value_tracker(5.0, 6.0);
    let mut complex_transform = Transform::new(complex, complex_target).with_config(AnimConfig {
        rate_func: RateFunc::linear(),
        ..AnimConfig::default()
    });
    complex_transform.begin(&mut stage).unwrap();
    complex_transform.interpolate(&mut stage, 0.25);
    assert_eq!(stage.tracker_complex_value(complex), Some((2.0, 0.0)));
    complex_transform.finish(&mut stage);
    assert_eq!(stage.tracker_complex_value(complex), Some((5.0, 6.0)));
}

#[test]
fn a_translation_transform_interpolates_placement_without_rewriting_points() {
    let mut stage = Stage::new();
    let points = [[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
    let source = vmob(&mut stage, &points, [1.0; 4]);
    let target = vmob(&mut stage, &points, [1.0; 4]);
    stage.shift(target, [8.0, -4.0, 0.0]);
    let object_points = stage.get_object_points(source).unwrap();
    let point_revision = stage.get(source).unwrap().buffer.field_revision("point");

    let mut transform = Transform::new(source, target);
    transform.begin(&mut stage).unwrap();
    transform.interpolate(&mut stage, 0.5);

    assert_eq!(stage.get_object_points(source).unwrap(), object_points);
    assert_eq!(
        stage.get(source).unwrap().buffer.field_revision("point"),
        point_revision
    );
    assert_eq!(
        stage.get_points(source).unwrap(),
        vec![[4.0, -2.0, 0.0], [5.0, -2.0, 0.0], [6.0, -2.0, 0.0]]
    );
    transform.finish(&mut stage);
}

#[test]
fn a_translation_transform_synchronizes_each_frame_into_a_live_view() {
    let mut stage = Stage::new();
    let points = [[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
    let source = vmob(&mut stage, &points, [1.0; 4]);
    let target = vmob(&mut stage, &points, [1.0; 4]);
    stage.shift(target, [8.0, -4.0, 0.0]);
    let view = stage
        .get_mut(source)
        .expect("live")
        .buffer
        .export_view(false);
    let mut transform = Transform::new(source, target).with_config(AnimConfig {
        rate_func: RateFunc::linear(),
        ..AnimConfig::default()
    });
    transform.begin(&mut stage).unwrap();

    transform.interpolate(&mut stage, 0.25);
    assert_eq!(view.read(0, "point"), Some(vec![2.0, -1.0, 0.0]));
    assert!(
        stage.placement(source).expect("live").is_identity(),
        "the pinned buffer is the authoritative world-space frame"
    );

    transform.interpolate(&mut stage, 0.75);
    assert_eq!(view.read(0, "point"), Some(vec![6.0, -3.0, 0.0]));
    assert!(
        stage.placement(source).expect("live").is_identity(),
        "frames derive from frozen endpoints instead of accumulating"
    );
    transform.finish(&mut stage);
}

#[test]
fn transform_recovers_after_an_intermediate_placement_is_baked() {
    let mut stage = Stage::new();
    let points = [[-1.0, 0.0, 0.0], [0.0; 3], [1.0, 0.0, 0.0]];
    let source = vmob(&mut stage, &points, [1.0; 4]);
    let target = vmob(&mut stage, &points, [1.0; 4]);
    let target_points = stage.get_points(target).unwrap();
    let mut transform = Transform::new(source, target)
        .with_start_prep(StartPrep {
            scale: Some(0.0),
            move_to: Some([2.0, 0.0, 0.0]),
            ..StartPrep::default()
        })
        .with_config(AnimConfig {
            rate_func: RateFunc::linear(),
            ..AnimConfig::default()
        });
    transform.begin(&mut stage).unwrap();

    transform.interpolate(&mut stage, 0.5);
    let midpoint = stage.get_points(source).unwrap();
    for (actual, expected) in
        midpoint
            .iter()
            .zip([[0.5, 0.0, 0.0], [1.0, 0.0, 0.0], [1.5, 0.0, 0.0]])
    {
        for (actual, expected) in actual.iter().zip(expected) {
            assert!((actual - expected).abs() < 1e-7);
        }
    }
    assert!(stage.bake_placement(source).unwrap());
    for (actual, expected) in stage.get_points(source).unwrap().iter().zip(&midpoint) {
        for (actual, expected) in actual.iter().zip(expected) {
            assert!((actual - expected).abs() < 1e-7);
        }
    }
    assert!(stage.placement(source).unwrap().is_identity());

    transform.interpolate(&mut stage, 1.0);
    assert_eq!(
        stage.get_points(source).unwrap(),
        target_points,
        "a transient record materialization must not freeze the midpoint geometry"
    );
    transform.finish(&mut stage);
}

#[test]
fn matching_data_locks_during_play_and_unlocks_at_finish() {
    let mut stage = Stage::new();
    let pts = [[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
    // Same points, different fill: point column matches → locked.
    let a = vmob(&mut stage, &pts, [1.0, 0.0, 0.0, 1.0]);
    let b = vmob(&mut stage, &pts, [0.0, 1.0, 0.0, 1.0]);
    let mut t = Transform::new(a, b);
    t.begin(&mut stage).unwrap();
    let buffer = &stage.get(a).unwrap().buffer;
    assert!(buffer.is_locked("point"), "identical column locked");
    assert!(!buffer.is_locked("fill_rgba"), "differing column live");
    t.finish(&mut stage);
    assert!(
        !stage.get(a).unwrap().buffer.is_locked("point"),
        "teardown unlocks (transform.py:74)"
    );
}

#[test]
fn updaters_disable_locking() {
    let mut stage = Stage::new();
    let pts = [[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
    let a = vmob(&mut stage, &pts, [1.0, 0.0, 0.0, 1.0]);
    let b = vmob(&mut stage, &pts, [0.0, 1.0, 0.0, 1.0]);
    stage.add_updater(a, |_, _| {}, false).unwrap();
    let mut t = Transform::new(a, b);
    t.begin(&mut stage).unwrap();
    assert!(
        !stage.get(a).unwrap().buffer.is_locked("point"),
        "lock_matching_data no-ops with updaters (mobject.py:1852)"
    );
}

#[test]
fn explicit_locks_before_begin_survive_matching_and_durable_snapshots() {
    for locked_field in ["fill_rgba", "stroke_width"] {
        let mut stage = Stage::new();
        let points = [[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
        let source = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
        let target = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
        stage
            .get_mut(source)
            .unwrap()
            .buffer
            .write_scalar_lanes("stroke_width", 4.0);
        stage
            .get_mut(target)
            .unwrap()
            .buffer
            .write_scalar_lanes("stroke_width", 9.0);
        stage
            .get_mut(source)
            .unwrap()
            .buffer
            .lock_data([locked_field]);
        let mut animation = Transform::new(source, target).with_config(AnimConfig {
            rate_func: RateFunc::linear(),
            ..AnimConfig::default()
        });
        animation.begin(&mut stage).unwrap();
        let buffer = &stage.get(source).unwrap().buffer;
        assert_eq!(buffer.locked_keys(), vec![locked_field]);
        assert!(!buffer.has_automatic_locks());

        let source_handle = stage.snapshot_handle(source).unwrap();
        let bytes = stage.snapshot_bytes().unwrap();
        let mut restored = Stage::new();
        let snapshot = fmn_mobject::Snapshot::from_bytes(&bytes, &restored).unwrap();
        restored.restore(&snapshot.snapshot);
        let restored_source = restored
            .resolve_snapshot_handle(source_handle.0, source_handle.1)
            .unwrap();
        let buffer = &restored.get(restored_source).unwrap().buffer;
        assert_eq!(buffer.locked_keys(), vec![locked_field]);
        assert!(!buffer.has_automatic_locks());

        stage.get_mut(target).unwrap().buffer.write_color_lanes(
            "fill_rgba",
            Some([0.0, 0.0, 1.0]),
            None,
        );
        animation.interpolate(&mut stage, 0.5);
        let buffer = &stage.get(source).unwrap().buffer;
        let expected_fill = if locked_field == "fill_rgba" {
            vec![1.0, 0.0, 0.0, 1.0]
        } else {
            vec![0.5, 0.0, 0.5, 1.0]
        };
        assert_eq!(buffer.read(0, "fill_rgba"), Some(expected_fill));
        assert_eq!(
            buffer.read(0, "stroke_width"),
            Some(vec![if locked_field == "stroke_width" {
                4.0
            } else {
                6.5
            }])
        );
        animation.finish(&mut stage);
    }
}

#[test]
fn copying_active_transforms_discards_only_automatic_locks() {
    for manual_stroke in [false, true] {
        let mut stage = Stage::new();
        let points = [[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
        let source = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
        stage
            .get_mut(source)
            .unwrap()
            .buffer
            .write_scalar_lanes("stroke_width", 4.0);
        if manual_stroke {
            stage
                .get_mut(source)
                .unwrap()
                .buffer
                .lock_data(["stroke_width"]);
        }
        let target = stage.copy_family(source).unwrap();
        let mut original = Transform::new(source, target);
        original.begin(&mut stage).unwrap();
        assert_eq!(
            stage.get(source).unwrap().buffer.has_automatic_locks(),
            !manual_stroke
        );
        let copied = stage.copy_family(source).unwrap();
        let buffer = &stage.get(copied).unwrap().buffer;
        assert!(!buffer.has_automatic_locks());
        assert!(!buffer.is_locked("fill_rgba"));
        assert!(!buffer.is_locked("point"));
        assert_eq!(buffer.is_locked("stroke_width"), manual_stroke);
        let target = stage.copy_family(copied).unwrap();
        stage.get_mut(target).unwrap().buffer.write_color_lanes(
            "fill_rgba",
            Some([0.0, 0.0, 1.0]),
            None,
        );
        stage
            .get_mut(target)
            .unwrap()
            .buffer
            .write_scalar_lanes("stroke_width", 9.0);
        let mut animation = Transform::new(copied, target).with_config(AnimConfig {
            rate_func: RateFunc::linear(),
            ..AnimConfig::default()
        });
        animation.begin(&mut stage).unwrap();
        animation.interpolate(&mut stage, 0.5);
        assert_eq!(
            stage.get(copied).unwrap().buffer.read(0, "fill_rgba"),
            Some(vec![0.5, 0.0, 0.5, 1.0])
        );
        assert_eq!(
            stage.get(copied).unwrap().buffer.read(0, "stroke_width"),
            Some(vec![if manual_stroke { 4.0 } else { 6.5 }])
        );
        animation.finish(&mut stage);
        original.finish(&mut stage);
    }
}

#[test]
fn new_transform_applies_starting_preparation_to_an_active_source() {
    let mut stage = Stage::new();
    let points = [[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
    let source = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
    let target = stage.copy_family(source).unwrap();
    let mut original = Transform::new(source, target);
    original.begin(&mut stage).unwrap();
    assert!(stage.get(source).unwrap().buffer.has_automatic_locks());
    let mut animation = Transform::new(source, target)
        .with_start_prep(StartPrep {
            opacity_zero: true,
            ..StartPrep::default()
        })
        .with_config(AnimConfig {
            rate_func: RateFunc::linear(),
            ..AnimConfig::default()
        });
    animation.begin(&mut stage).unwrap();
    assert_eq!(
        stage.get(source).unwrap().buffer.read(0, "fill_rgba"),
        Some(vec![1.0, 0.0, 0.0, 0.0])
    );
    animation.interpolate(&mut stage, 0.5);
    assert_eq!(
        stage.get(source).unwrap().buffer.read(0, "fill_rgba"),
        Some(vec![1.0, 0.0, 0.0, 0.5])
    );
    animation.finish(&mut stage);
    original.finish(&mut stage);
}

#[test]
fn direct_interpolation_does_not_inherit_another_transforms_matching_assumptions() {
    let mut stage = Stage::new();
    let points = [[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
    let source = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
    let target = stage.copy_family(source).unwrap();
    let mut animation = Transform::new(source, target);
    animation.begin(&mut stage).unwrap();
    let other = vmob(&mut stage, &points, [0.0, 0.0, 1.0, 1.0]);
    let starting = animation.state().starting_mobject().unwrap();
    fmn_anim::transform::interpolate_fields(
        &mut stage,
        source,
        starting,
        other,
        0.5,
        PathFunc::Straight,
    );
    assert_eq!(
        stage.get(source).unwrap().buffer.read(0, "fill_rgba"),
        Some(vec![0.5, 0.0, 0.5, 1.0])
    );
    animation.finish(&mut stage);
}

#[test]
fn writable_target_views_keep_matching_geometry_and_style_live() {
    for descendant in [false, true] {
        for view_before_begin in [false, true] {
            for detach_before_sample in [false, true] {
                let mut stage = Stage::new();
                let points = [[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
                let source_member = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
                let target_member = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
                let (source, target) = if descendant {
                    let source = stage.add(Mobject::new());
                    let target = stage.add(Mobject::new());
                    stage.attach(source, source_member).unwrap();
                    stage.attach(target, target_member).unwrap();
                    (source, target)
                } else {
                    (source_member, target_member)
                };
                let mut view = view_before_begin.then(|| {
                    stage
                        .get_mut(target_member)
                        .unwrap()
                        .buffer
                        .export_view(true)
                });
                let mut animation = Transform::new(source, target).with_config(AnimConfig {
                    rate_func: RateFunc::linear(),
                    ..AnimConfig::default()
                });
                animation.begin(&mut stage).unwrap();
                assert_eq!(animation.target_copy(), Some(target));

                for (alpha, target_x, target_fill, expected_x, expected_fill) in [
                    (
                        0.5,
                        [2.0, 3.0, 4.0],
                        [0.0, 1.0, 0.0, 1.0],
                        [1.0, 2.0, 3.0],
                        [0.5, 0.5, 0.0, 1.0],
                    ),
                    (
                        0.75,
                        [4.0, 5.0, 6.0],
                        [0.0, 0.0, 1.0, 1.0],
                        [3.0, 4.0, 5.0],
                        [0.25, 0.0, 0.75, 1.0],
                    ),
                ] {
                    let writer = view.get_or_insert_with(|| {
                        stage
                            .get_mut(target_member)
                            .unwrap()
                            .buffer
                            .export_view(true)
                    });
                    for (index, x) in target_x.into_iter().enumerate() {
                        assert!(writer.write_foreign(index, "point", &[x, 0.0, 0.0]));
                        assert!(writer.write_foreign(index, "fill_rgba", &target_fill));
                    }
                    if detach_before_sample {
                        drop(view.take());
                    }
                    animation.interpolate(&mut stage, alpha);
                    assert_eq!(
                        points_of(&stage, source_member),
                        expected_x
                            .into_iter()
                            .flat_map(|x| [x, 0.0, 0.0])
                            .collect::<Vec<_>>(),
                        "descendant={descendant}, early_view={view_before_begin}, detached={detach_before_sample}"
                    );
                    assert_eq!(
                        stage
                            .get(source_member)
                            .unwrap()
                            .buffer
                            .read_column("fill_rgba")
                            .unwrap(),
                        expected_fill.repeat(3)
                    );
                }
                animation.finish(&mut stage);
            }
        }
    }
}

#[test]
fn late_field_views_on_starting_or_destination_records_do_not_freeze_style() {
    for edit_starting in [false, true] {
        let mut stage = Stage::new();
        let points = [[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
        let source = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
        let target = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
        let mut animation = Transform::new(source, target).with_config(AnimConfig {
            rate_func: RateFunc::linear(),
            ..AnimConfig::default()
        });
        animation.begin(&mut stage).unwrap();
        let edited = if edit_starting {
            animation.state().starting_mobject().unwrap()
        } else {
            source
        };
        let view = stage
            .get_mut(edited)
            .unwrap()
            .buffer
            .export_field_view("fill_rgba", true)
            .unwrap();
        let point_revision = stage.get(source).unwrap().buffer.field_revision("point");
        for (alpha, color, blended) in [
            (0.25, [0.0, 1.0, 0.0, 1.0], [0.25, 0.75, 0.0, 1.0]),
            (0.5, [0.0, 0.0, 1.0, 1.0], [0.5, 0.0, 0.5, 1.0]),
        ] {
            for index in 0..3 {
                assert!(view.write_foreign(index, "fill_rgba", &color));
            }
            animation.interpolate(&mut stage, alpha);
            let buffer = &stage.get(source).unwrap().buffer;
            let expected = if edit_starting {
                blended
            } else {
                [1.0, 0.0, 0.0, 1.0]
            };
            assert_eq!(buffer.read_column("fill_rgba").unwrap(), expected.repeat(3));
            assert!(
                buffer.is_locked("point"),
                "an untouched field keeps its equality proof"
            );
            assert_eq!(buffer.field_revision("point"), point_revision);
        }
        animation.finish(&mut stage);
    }
}

#[test]
fn late_target_geometry_writes_use_world_endpoints_on_the_first_sample() {
    let mut stage = Stage::new();
    let points = [[1.0, 0.0, 0.0], [2.0, 0.0, 0.0], [3.0, 0.0, 0.0]];
    let source = vmob(&mut stage, &points, [1.0; 4]);
    let target = vmob(&mut stage, &points, [1.0; 4]);
    stage.scale(target, 2.0);
    let mut animation = Transform::new(source, target).with_config(AnimConfig {
        rate_func: RateFunc::linear(),
        ..AnimConfig::default()
    });
    animation.begin(&mut stage).unwrap();
    assert_eq!(animation.target_copy(), Some(target));
    let view = stage
        .get_mut(target)
        .unwrap()
        .buffer
        .export_field_view("point", true)
        .unwrap();
    for (index, x) in [2.0, 4.0, 6.0].into_iter().enumerate() {
        assert!(view.write_foreign(index, "point", &[x, 0.0, 0.0]));
    }
    let target_points = stage.get_points(target).unwrap();
    for alpha in [0.5, 0.25, 1.0] {
        animation.interpolate(&mut stage, alpha);
        let expected: Vec<_> = points
            .iter()
            .zip(&target_points)
            .map(|(&from, &to)| PathFunc::Straight.eval(from, to, alpha))
            .collect();
        assert_eq!(stage.get_points(source).unwrap(), expected);
        assert!(stage.placement(source).unwrap().is_identity());
    }
    animation.finish(&mut stage);
}

#[test]
fn explicit_point_locks_only_yield_to_existing_record_materialization() {
    for (live_source_view, bake_source) in [(false, false), (true, false), (false, true)] {
        let mut stage = Stage::new();
        let source = vmob(&mut stage, &[[1.0, 0.0, 0.0]], [1.0; 4]);
        let target = vmob(&mut stage, &[[1.0, 0.0, 0.0]], [1.0; 4]);
        stage
            .set_placement(
                target,
                Placement::new(
                    [[2.0, 0.0, 0.0], [0.0, 2.0, 0.0], [0.0, 0.0, 2.0]],
                    [0.0; 3],
                ),
            )
            .unwrap();
        let mut animation = Transform::new(source, target).with_config(AnimConfig {
            rate_func: RateFunc::linear(),
            ..AnimConfig::default()
        });
        animation.begin(&mut stage).unwrap();
        assert_eq!(animation.target_copy(), Some(target));
        stage.get_mut(source).unwrap().buffer.lock_data(["point"]);
        let source_view = live_source_view.then(|| {
            stage
                .get_mut(source)
                .unwrap()
                .buffer
                .export_field_view("point", false)
                .unwrap()
        });
        if bake_source {
            animation.interpolate(&mut stage, 0.25);
            assert!(stage.bake_placement(source).unwrap());
        }
        let target_view = stage
            .get_mut(target)
            .unwrap()
            .buffer
            .export_field_view("point", true)
            .unwrap();
        assert!(target_view.write_foreign(0, "point", &[2.0, 0.0, 0.0]));
        for alpha in [0.5, 0.75] {
            animation.interpolate(&mut stage, alpha);
            let materialized = live_source_view || bake_source;
            let expected_x = if materialized {
                1.0 + 3.0 * alpha
            } else {
                1.0 + alpha
            };
            assert_eq!(
                stage.get_points(source).unwrap(),
                vec![[expected_x, 0.0, 0.0]],
                "live_source_view={live_source_view}, bake_source={bake_source}"
            );
            let buffer = &stage.get(source).unwrap().buffer;
            assert!(buffer.is_locked("point"));
            assert!(!buffer.has_automatic_locks());
            if materialized {
                assert!(stage.placement(source).unwrap().is_identity());
                if let Some(view) = &source_view {
                    assert_eq!(view.read(0, "point"), buffer.read(0, "point"));
                }
            } else {
                assert_eq!(buffer.read(0, "point"), Some(vec![1.0, 0.0, 0.0]));
                assert!(!stage.placement(source).unwrap().is_identity());
            }
        }
        animation.finish(&mut stage);
    }
}

#[test]
fn explicit_relocking_after_begin_is_not_owned_by_transform() {
    let mut stage = Stage::new();
    let points = [[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
    let source = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
    let target = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
    let mut animation = Transform::new(source, target);
    animation.begin(&mut stage).unwrap();
    let buffer = &mut stage.get_mut(source).unwrap().buffer;
    let keys: Vec<_> = buffer
        .locked_keys()
        .into_iter()
        .map(str::to_owned)
        .collect();
    buffer.lock_data(keys.iter().map(String::as_str));
    let view = stage
        .get_mut(target)
        .unwrap()
        .buffer
        .export_field_view("fill_rgba", true)
        .unwrap();
    for index in 0..3 {
        assert!(view.write_foreign(index, "fill_rgba", &[0.0, 1.0, 0.0, 1.0]));
    }
    animation.interpolate(&mut stage, 0.5);
    let buffer = &stage.get(source).unwrap().buffer;
    assert!(buffer.is_locked("fill_rgba"));
    assert_eq!(
        buffer.read_column("fill_rgba").unwrap(),
        [1.0, 0.0, 0.0, 1.0].repeat(3)
    );
    animation.finish(&mut stage);
}

#[test]
fn matching_style_defaults_are_rechecked_without_a_record_revision() {
    let mut stage = Stage::new();
    let source = stage.add(Mobject::new());
    let target = stage.add(Mobject::new());
    for mob in [source, target] {
        stage
            .get_mut(mob)
            .unwrap()
            .buffer
            .write_default_record("rgba", &[1.0, 0.0, 0.0, 1.0]);
    }
    let mut animation = Transform::new(source, target).with_config(AnimConfig {
        rate_func: RateFunc::linear(),
        ..AnimConfig::default()
    });
    animation.begin(&mut stage).unwrap();
    let buffer = &mut stage.get_mut(target).unwrap().buffer;
    let revision = buffer.field_revision("rgba");
    buffer.write_default_record("rgba", &[0.0, 1.0, 0.0, 1.0]);
    assert_eq!(buffer.field_revision("rgba"), revision);
    animation.interpolate(&mut stage, 0.5);
    assert_eq!(
        stage.get(source).unwrap().buffer.default_record("rgba"),
        Some(vec![0.5, 0.5, 0.0, 1.0])
    );
    animation.finish(&mut stage);
}

#[test]
fn explicit_partial_lock_keeps_other_fields_live_after_begin() {
    let mut stage = Stage::new();
    let points = [[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
    let source = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
    let target = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
    stage
        .get_mut(source)
        .unwrap()
        .buffer
        .write_range("stroke_width", 0, &[2.0; 3]);
    stage
        .get_mut(target)
        .unwrap()
        .buffer
        .write_range("stroke_width", 0, &[8.0; 3]);
    let mut animation = Transform::new(source, target).with_config(AnimConfig {
        rate_func: RateFunc::linear(),
        ..AnimConfig::default()
    });
    animation.begin(&mut stage).unwrap();
    let buffer = &mut stage.get_mut(source).unwrap().buffer;
    assert!(buffer.has_automatic_locks());
    buffer.lock_data(["stroke_width"]);
    assert!(!buffer.has_automatic_locks());
    assert!(!buffer.is_locked("point"));
    assert!(!buffer.is_locked("fill_rgba"));
    let view = stage.get_mut(target).unwrap().buffer.export_view(true);
    for (index, x) in [2.0, 3.0, 4.0].into_iter().enumerate() {
        assert!(view.write_foreign(index, "point", &[x, 0.0, 0.0]));
        assert!(view.write_foreign(index, "fill_rgba", &[0.0, 1.0, 0.0, 1.0]));
    }
    animation.interpolate(&mut stage, 0.5);
    assert_eq!(
        points_of(&stage, source),
        vec![1.0, 0.0, 0.0, 2.0, 0.0, 0.0, 3.0, 0.0, 0.0]
    );
    let buffer = &stage.get(source).unwrap().buffer;
    assert_eq!(
        buffer.read_column("fill_rgba").unwrap(),
        [0.5, 0.5, 0.0, 1.0].repeat(3)
    );
    assert_eq!(buffer.read_column("stroke_width").unwrap(), vec![2.0; 3]);
    animation.finish(&mut stage);
}

#[test]
fn cloned_transform_revalidates_matching_locks_in_a_viewed_snapshot() {
    let mut stage = Stage::new();
    let points = [[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
    let source = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
    let target = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
    let mut animation = Transform::new(source, target).with_config(AnimConfig {
        rate_func: RateFunc::linear(),
        ..AnimConfig::default()
    });
    animation.begin(&mut stage).unwrap();
    let view = stage
        .get_mut(target)
        .unwrap()
        .buffer
        .export_field_view("fill_rgba", true)
        .unwrap();
    for index in 0..3 {
        assert!(view.write_foreign(index, "fill_rgba", &[0.0, 1.0, 0.0, 1.0]));
    }
    let mut frozen_stage = stage.snapshot().materialize();
    let mut frozen_animation = animation.clone();
    for index in 0..3 {
        assert!(view.write_foreign(index, "fill_rgba", &[0.0, 0.0, 1.0, 1.0]));
    }
    frozen_animation.interpolate(&mut frozen_stage, 0.5);
    animation.interpolate(&mut stage, 0.5);
    assert_eq!(
        frozen_stage
            .get(source)
            .unwrap()
            .buffer
            .read_column("fill_rgba")
            .unwrap(),
        [0.5, 0.5, 0.0, 1.0].repeat(3)
    );
    assert_eq!(
        stage
            .get(source)
            .unwrap()
            .buffer
            .read_column("fill_rgba")
            .unwrap(),
        [0.5, 0.0, 0.5, 1.0].repeat(3)
    );
    frozen_animation.finish(&mut frozen_stage);
    animation.finish(&mut stage);
}

#[allow(clippy::cast_possible_truncation)]
fn moving_target(stage: &mut Stage, target: Mob, calls: Rc<RefCell<Vec<(Mob, f64)>>>) {
    stage
        .add_dt_updater(
            target,
            move |stage, current, dt| {
                calls.borrow_mut().push((current, dt));
                let buffer = &mut stage.get_mut(current).unwrap().buffer;
                let mut points = buffer.read_column("point").unwrap();
                let mut fill = buffer.read_column("fill_rgba").unwrap();
                for point in points.as_chunks_mut::<3>().0 {
                    point[0] += (2.0 * dt) as f32;
                }
                for color in fill.as_chunks_mut::<4>().0 {
                    color[0] -= dt as f32;
                    color[1] += dt as f32;
                }
                buffer.write_range("point", 0, &points);
                buffer.write_range("fill_rgba", 0, &fill);
            },
            false,
        )
        .unwrap();
}

#[test]
fn target_only_updaters_keep_initially_equal_geometry_and_style_live() {
    for descendant in [false, true] {
        for suspend_mobject_updating in [false, true] {
            let mut stage = Stage::new();
            let points = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]];
            let source_member = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
            let target_member = vmob(&mut stage, &points, [1.0, 0.0, 0.0, 1.0]);
            let (source, target) = if descendant {
                let source = stage.add(Mobject::new());
                let target = stage.add(Mobject::new());
                stage.attach(source, source_member).unwrap();
                stage.attach(target, target_member).unwrap();
                (source, target)
            } else {
                (source_member, target_member)
            };
            let calls = Rc::new(RefCell::new(Vec::new()));
            moving_target(&mut stage, target_member, Rc::clone(&calls));
            let mut animation = Transform::new(source, target).with_config(AnimConfig {
                rate_func: RateFunc::linear(),
                suspend_mobject_updating,
                ..AnimConfig::default()
            });
            animation.begin(&mut stage).unwrap();
            assert_eq!(animation.target_copy(), Some(target));
            let buffer = &stage.get(source_member).unwrap().buffer;
            assert!(!buffer.is_locked("point"));
            assert!(!buffer.is_locked("fill_rgba"));

            animation.update_mobjects(&mut stage, 0.5);
            animation.interpolate(&mut stage, 0.5);
            assert_eq!(
                points_of(&stage, source_member),
                vec![0.5, 0.0, 0.0, 1.5, 0.0, 0.0, 2.5, 0.0, 0.0]
            );
            assert_eq!(
                stage
                    .get(source_member)
                    .unwrap()
                    .buffer
                    .read_column("fill_rgba")
                    .unwrap(),
                [0.75, 0.25, 0.0, 1.0].repeat(3)
            );
            assert_eq!(*calls.borrow(), vec![(target_member, 0.5)]);

            animation.update_mobjects(&mut stage, 0.5);
            animation.interpolate(&mut stage, 1.0);
            assert_eq!(
                points_of(&stage, source_member),
                vec![2.0, 0.0, 0.0, 3.0, 0.0, 0.0, 4.0, 0.0, 0.0]
            );
            assert_eq!(
                stage
                    .get(source_member)
                    .unwrap()
                    .buffer
                    .read_column("fill_rgba")
                    .unwrap(),
                [0.0, 1.0, 0.0, 1.0].repeat(3)
            );
            assert_eq!(
                *calls.borrow(),
                vec![(target_member, 0.5), (target_member, 0.5)]
            );
            animation.finish(&mut stage);
        }
    }
}

#[test]
fn distinct_original_and_aligned_targets_each_update_once_before_interpolation() {
    for target_points in [
        vec![[4.0, 0.0, 0.0], [5.0, 1.0, 0.0], [6.0, 0.0, 0.0]],
        vec![
            [4.0, 0.0, 0.0],
            [5.0, 1.0, 0.0],
            [6.0, 0.0, 0.0],
            [7.0, 1.0, 0.0],
            [8.0, 0.0, 0.0],
        ],
    ] {
        let mut stage = Stage::new();
        let source = vmob(
            &mut stage,
            &[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]],
            [1.0, 0.0, 0.0, 1.0],
        );
        let target = vmob(&mut stage, &target_points, [1.0, 0.0, 0.0, 1.0]);
        let calls = Rc::new(RefCell::new(Vec::new()));
        moving_target(&mut stage, target, Rc::clone(&calls));
        let mut animation = Transform::new(source, target).with_config(AnimConfig {
            rate_func: RateFunc::linear(),
            ..AnimConfig::default()
        });
        animation.begin(&mut stage).unwrap();
        let aligned = animation.target_copy().unwrap();
        assert_ne!(target, aligned);

        animation.update_mobjects(&mut stage, 0.5);
        assert_eq!(*calls.borrow(), vec![(target, 0.5), (aligned, 0.5)]);
        let expected: Vec<[f64; 3]> = target_points
            .iter()
            .map(|point| [point[0] + 1.0, point[1], point[2]])
            .collect();
        assert_eq!(stage.get_points(target).unwrap(), expected);
        assert_eq!(stage.get_points(aligned).unwrap(), expected);
        animation.interpolate(&mut stage, 1.0);
        assert_eq!(stage.get_points(source).unwrap(), expected);
        assert_eq!(
            stage
                .get(source)
                .unwrap()
                .buffer
                .read_column("fill_rgba")
                .unwrap(),
            [0.5, 0.5, 0.0, 1.0].repeat(target_points.len())
        );
        animation.finish(&mut stage);
    }
}

#[test]
fn self_target_updaters_leave_the_source_for_the_scene_and_tick_copies_once() {
    let mut stage = Stage::new();
    let source = vmob(&mut stage, &[[0.0, 0.0, 0.0]], [1.0, 0.0, 0.0, 1.0]);
    let calls = Rc::new(RefCell::new(Vec::new()));
    moving_target(&mut stage, source, Rc::clone(&calls));
    let mut animation = Transform::new(source, source).with_config(AnimConfig {
        rate_func: RateFunc::linear(),
        suspend_mobject_updating: true,
        ..AnimConfig::default()
    });
    animation.begin(&mut stage).unwrap();
    let starting = animation.state().starting_mobject().unwrap();
    let target_copy = animation.target_copy().unwrap();
    assert_ne!(source, target_copy);
    assert!(stage.is_updating_suspended(source));

    animation.update_mobjects(&mut stage, 0.5);
    assert_eq!(*calls.borrow(), vec![(starting, 0.5), (target_copy, 0.5)]);
    assert_eq!(points_of(&stage, source), vec![0.0, 0.0, 0.0]);
    animation.interpolate(&mut stage, 0.5);
    assert_eq!(points_of(&stage, source), vec![1.0, 0.0, 0.0]);
    assert_eq!(
        stage
            .get(source)
            .unwrap()
            .buffer
            .read_column("fill_rgba")
            .unwrap(),
        vec![0.5, 0.5, 0.0, 1.0]
    );
    animation.finish(&mut stage);
}

#[test]
fn apply_method_preserves_the_original_generated_targets_updater() {
    let mut stage = Stage::new();
    let source = vmob(
        &mut stage,
        &[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]],
        [1.0, 0.0, 0.0, 1.0],
    );
    let generated = Rc::new(Cell::new(None));
    let captured_target = Rc::clone(&generated);
    let calls = Rc::new(RefCell::new(Vec::new()));
    let target_calls = Rc::clone(&calls);
    let mut animation = ApplyMethod::new(source, move |stage, target| {
        captured_target.set(Some(target));
        let buffer = &mut stage.get_mut(target).unwrap().buffer;
        buffer.resize(5).unwrap();
        buffer.write_range(
            "point",
            0,
            &[
                0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 2.0, 0.0, 0.0, 3.0, 1.0, 0.0, 4.0, 0.0, 0.0,
            ],
        );
        buffer.write_range("fill_rgba", 0, &[1.0, 0.0, 0.0, 1.0].repeat(5));
        moving_target(stage, target, Rc::clone(&target_calls));
        Ok(())
    })
    .with_config(AnimConfig {
        rate_func: RateFunc::linear(),
        ..AnimConfig::default()
    });
    animation.begin(&mut stage).unwrap();
    let target = generated.get().unwrap();
    let aligned = animation.target_copy().unwrap();
    assert_ne!(target, aligned);

    animation.update_mobjects(&mut stage, 0.5);
    assert_eq!(*calls.borrow(), vec![(target, 0.5), (aligned, 0.5)]);
    assert_eq!(points_of(&stage, target)[0], 1.0);
    animation.interpolate(&mut stage, 1.0);
    assert_eq!(points_of(&stage, source), points_of(&stage, target));
    assert_eq!(
        stage
            .get(source)
            .unwrap()
            .buffer
            .read_column("fill_rgba")
            .unwrap(),
        [0.5, 0.5, 0.0, 1.0].repeat(5)
    );
    animation.finish(&mut stage);
}

#[test]
fn method_animation_keeps_the_original_built_target_updating_after_geometry_bake() {
    let mut stage = Stage::new();
    let source = vmob(
        &mut stage,
        &[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]],
        [1.0, 0.0, 0.0, 1.0],
    );
    let built = source
        .animate()
        .shift([1.0, 0.0, 0.0])
        .and_then(|builder| builder.build(&mut stage))
        .unwrap();
    let target = built.target;
    stage.get_mut(target).unwrap().buffer.write_range(
        "point",
        0,
        &[4.0, 0.0, 0.0, 5.0, 0.0, 0.0, 6.0, 0.0, 0.0],
    );
    let calls = Rc::new(RefCell::new(Vec::new()));
    moving_target(&mut stage, target, Rc::clone(&calls));
    let mut animation = MethodAnimation::new(built).unwrap();
    animation.begin(&mut stage).unwrap();
    let interpolation_mobjects = animation.all_mobjects();
    assert_eq!(interpolation_mobjects.len(), 3);
    let aligned = interpolation_mobjects[2];
    assert_ne!(target, aligned);

    animation.update_mobjects(&mut stage, 0.5);
    assert_eq!(*calls.borrow(), vec![(target, 0.5), (aligned, 0.5)]);
    animation.interpolate(&mut stage, 1.0);
    assert_eq!(
        points_of(&stage, source),
        vec![6.0, 0.0, 0.0, 7.0, 0.0, 0.0, 8.0, 0.0, 0.0]
    );
    assert_eq!(points_of(&stage, source), points_of(&stage, target));
    assert_eq!(
        stage
            .get(source)
            .unwrap()
            .buffer
            .read_column("fill_rgba")
            .unwrap(),
        [0.5, 0.5, 0.0, 1.0].repeat(3)
    );
    animation.finish(&mut stage);
}

#[test]
fn arc_transform_bulges_off_the_straight_line() {
    let mut stage = Stage::new();
    let a = vmob(&mut stage, &[[1.0, 0.0, 0.0]], [1.0; 4]);
    let b = vmob(&mut stage, &[[-1.0, 0.0, 0.0]], [1.0; 4]);
    let mut t = Transform::new(a, b).with_path_arc(std::f64::consts::PI, [0.0, 0.0, 1.0]);
    t.begin(&mut stage).unwrap();
    t.interpolate(&mut stage, 0.5);
    let p = points_of(&stage, a);
    assert!(
        (f64::from(p[1]) - 1.0).abs() < 1e-6,
        "midpoint rides the semicircle, not the chord (got y = {})",
        p[1]
    );
    t.finish(&mut stage);
}

#[test]
fn transform_is_pure_for_the_classifier() {
    let mut stage = Stage::new();
    let a = vmob(&mut stage, &[[0.0; 3]], [1.0; 4]);
    let b = vmob(&mut stage, &[[1.0, 0.0, 0.0]], [1.0; 4]);
    let mut t: Box<dyn Animation> = Box::new(Transform::new(a, b));
    t.begin(&mut stage).unwrap();
    let mut anims = vec![t];
    assert!(
        classify_play(&stage, &anims).is_pure(),
        "Transform joins the Pure allowlist"
    );
    anims[0].finish(&mut stage);
}

// ------------------------------------------------------------------- zoo

#[test]
fn move_to_target_and_restore_consume_the_links() {
    let mut stage = Stage::new();
    let a = vmob(&mut stage, &[[0.0; 3]], [1.0; 4]);
    assert!(matches!(
        fmn_anim::move_to_target(&stage, a),
        Err(AnimError::MissingTarget)
    ));
    assert!(matches!(
        fmn_anim::restore(&stage, a),
        Err(AnimError::MissingSavedState)
    ));

    stage.save_state(a).unwrap();
    let target = stage.generate_target(a).unwrap();
    stage.shift(target, [3.0, 0.0, 0.0]);
    let mut t = fmn_anim::move_to_target(&stage, a).unwrap();
    t.begin(&mut stage).unwrap();
    t.interpolate(&mut stage, 1.0);
    t.finish(&mut stage);
    assert_eq!(points_of(&stage, a), vec![3.0, 0.0, 0.0]);

    let mut back = fmn_anim::restore(&stage, a).unwrap();
    back.begin(&mut stage).unwrap();
    back.interpolate(&mut stage, 1.0);
    back.finish(&mut stage);
    assert_eq!(points_of(&stage, a), vec![0.0, 0.0, 0.0], "restored");
}

#[test]
fn scale_in_place_and_replacement_flag() {
    let mut stage = Stage::new();
    let a = vmob(
        &mut stage,
        &[[-1.0, 0.0, 0.0], [0.0, 0.0, 0.0], [1.0, 0.0, 0.0]],
        [1.0; 4],
    );
    let mut t = fmn_anim::scale_in_place(&mut stage, a, 2.0).unwrap();
    assert!(!t.replaces_mobject_in_scene());
    t.begin(&mut stage).unwrap();
    t.interpolate(&mut stage, 1.0);
    t.finish(&mut stage);
    let p = points_of(&stage, a);
    assert_eq!((p[0], p[6]), (-2.0, 2.0), "doubled about the center");

    let b = vmob(&mut stage, &[[0.0; 3]], [1.0; 4]);
    assert!(fmn_anim::replacement_transform(a, b).replaces_mobject_in_scene());
}

#[test]
fn swap_exchanges_centers() {
    let mut stage = Stage::new();
    let a = vmob(&mut stage, &[[0.0; 3]], [1.0; 4]);
    let b = vmob(&mut stage, &[[4.0, 0.0, 0.0]], [1.0; 4]);
    let mut anims = fmn_anim::swap(&mut stage, a, b).unwrap();
    for t in &mut anims {
        t.begin(&mut stage).unwrap();
    }
    for t in &mut anims {
        t.interpolate(&mut stage, 1.0);
        t.finish(&mut stage);
    }
    // The 90° arc path leaves a ~1e-16 sin(θ) residue at alpha 1, exactly
    // as the Reference's float arithmetic does — compare at tolerance.
    for (mob, expect) in [(a, [4.0, 0.0, 0.0]), (b, [0.0, 0.0, 0.0])] {
        let center = stage.get_center(mob);
        for k in 0..3 {
            assert!(
                (center[k] - expect[k]).abs() < 1e-12,
                "center {center:?} vs {expect:?}"
            );
        }
    }
}

// ------------------------------------------------- late transform zoo

use fmn_anim::{
    apply_complex_function, apply_matrix_2d, apply_pointwise_function_to_center, fade_to_color,
};

#[test]
fn apply_matrix_lands_the_mapped_points() {
    let mut stage = Stage::new();
    let mob = vmob(
        &mut stage,
        &[[1.0, 0.0, 0.0], [2.0, 0.0, 0.0], [3.0, 0.0, 0.0]],
        [0.1, 0.2, 0.3, 1.0],
    );
    // Scale x by 2, y by 3.
    let mut anim = apply_matrix_2d(&mut stage, mob, [[2.0, 0.0], [0.0, 3.0]]).unwrap();
    assert_eq!(anim.state().config.name, "ApplyMatrix");
    assert_eq!(anim.state().config.run_time, 3.0);
    anim.begin(&mut stage).unwrap();
    anim.finish(&mut stage);
    let xs: Vec<f32> = points_of(&stage, mob)
        .as_chunks::<3>()
        .0
        .iter()
        .map(|c| c[0])
        .collect();
    assert_eq!(xs, vec![2.0, 4.0, 6.0]);
}

#[test]
fn fade_to_color_lands_the_rgb() {
    let mut stage = Stage::new();
    let mob = vmob(
        &mut stage,
        &[[0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]],
        [0.1, 0.2, 0.3, 1.0],
    );
    let mut anim = fade_to_color(&mut stage, mob, [0.0, 1.0, 0.0]).unwrap();
    anim.begin(&mut stage).unwrap();
    anim.finish(&mut stage);
    let fill = stage
        .get(mob)
        .unwrap()
        .buffer
        .read_column("fill_rgba")
        .unwrap();
    assert_eq!(&fill[..4], &[0.0, 1.0, 0.0, 1.0]);
}

#[test]
fn apply_complex_function_derives_the_path_arc() {
    let mut stage = Stage::new();
    let mob = vmob(
        &mut stage,
        &[[1.0, 0.0, 0.0], [2.0, 0.0, 0.0], [3.0, 0.0, 0.0]],
        [0.1, 0.2, 0.3, 1.0],
    );
    // f(z) = i·z: rotate the plane 90°; arg(f(1)) = π/2 becomes path_arc.
    let mut anim = apply_complex_function(&mut stage, mob, |re, im| (-im, re)).unwrap();
    assert_eq!(anim.state().config.name, "ApplyComplexFunction");
    anim.begin(&mut stage).unwrap();
    anim.finish(&mut stage);
    let pts = points_of(&stage, mob);
    let (xs, ys): (Vec<f32>, Vec<f32>) =
        pts.as_chunks::<3>().0.iter().map(|c| (c[0], c[1])).unzip();
    for x in xs {
        assert!(x.abs() < 1e-5, "x collapses to 0");
    }
    assert_eq!(ys, vec![1.0, 2.0, 3.0]);
}

#[test]
fn apply_pointwise_function_to_center_moves_to_mapped_center() {
    let mut stage = Stage::new();
    let mob = vmob(
        &mut stage,
        &[[1.0, 0.0, 0.0], [2.0, 0.0, 0.0], [3.0, 0.0, 0.0]],
        [0.1, 0.2, 0.3, 1.0],
    );
    let mut anim =
        apply_pointwise_function_to_center(&mut stage, mob, |c| [c[0] + 10.0, c[1], c[2]]).unwrap();
    anim.begin(&mut stage).unwrap();
    anim.finish(&mut stage);
    let center = stage.get_center(mob);
    assert!((center[0] - 12.0).abs() < 1e-5);
}

// ---------------------------------------------------- point-less box (C-33)

#[test]
fn point_less_transform_interpolates_defaults_without_locking_different_styles() {
    let mut stage = Stage::new();
    let source = vmob(&mut stage, &[], [0.0; 4]);
    let target = vmob(&mut stage, &[], [0.0; 4]);
    for (mob, fill, width) in [
        (source, [1.0, 0.0, 0.0, 0.25], 2.0),
        (target, [0.0, 0.0, 1.0, 0.75], 6.0),
    ] {
        let buffer = &mut stage.get_mut(mob).unwrap().buffer;
        buffer.write_default_record("fill_rgba", &fill);
        buffer.write_scalar_lanes("stroke_width", width);
    }
    let mut animation = Transform::new(source, target).with_config(AnimConfig {
        rate_func: RateFunc::linear(),
        ..AnimConfig::default()
    });
    animation.begin(&mut stage).unwrap();
    assert!(!stage.get(source).unwrap().buffer.is_locked("fill_rgba"));
    animation.interpolate(&mut stage, 0.5);
    let buffer = &stage.get(source).unwrap().buffer;
    assert!(buffer.is_empty());
    assert_eq!(
        buffer.default_record("fill_rgba").unwrap(),
        [0.5, 0.0, 0.5, 0.5]
    );
    assert_eq!(buffer.default_record("stroke_width").unwrap(), [4.0]);
    assert_eq!(
        stage
            .get(target)
            .unwrap()
            .buffer
            .default_record("fill_rgba")
            .unwrap(),
        [0.0, 0.0, 1.0, 0.75]
    );
    animation.finish(&mut stage);
    let buffer = &mut stage.get_mut(source).unwrap().buffer;
    assert_eq!(
        buffer.default_record("fill_rgba").unwrap(),
        [0.0, 0.0, 1.0, 0.75]
    );
    // Later point creation must adopt the completed animation's style.
    buffer.resize(3).unwrap();
    assert_eq!(
        buffer.read_column("fill_rgba").unwrap(),
        [0.0, 0.0, 1.0, 0.75].repeat(3)
    );
    assert_eq!(buffer.read_column("stroke_width").unwrap(), [6.0; 3]);
}

#[test]
fn point_less_interpolation_honors_explicit_locks_and_snapshot_isolation() {
    let mut stage = Stage::new();
    let source = vmob(&mut stage, &[], [0.0; 4]);
    let target = vmob(&mut stage, &[], [0.0; 4]);
    stage
        .get_mut(source)
        .unwrap()
        .buffer
        .write_default_record("fill_rgba", &[1.0, 0.0, 0.0, 0.25]);
    stage
        .get_mut(target)
        .unwrap()
        .buffer
        .write_default_record("fill_rgba", &[0.0, 1.0, 0.0, 0.75]);
    stage
        .get_mut(source)
        .unwrap()
        .buffer
        .write_scalar_lanes("stroke_width", 2.0);
    stage
        .get_mut(target)
        .unwrap()
        .buffer
        .write_scalar_lanes("stroke_width", 8.0);
    let live = stage.copy_family(source).unwrap();
    stage
        .get_mut(live)
        .unwrap()
        .buffer
        .lock_data(["stroke_width"]);
    let before = stage.get(live).unwrap().buffer.snapshot_clone();
    fmn_anim::interpolate_fields(&mut stage, live, source, target, 0.5, PathFunc::Straight);
    let buffer = &stage.get(live).unwrap().buffer;
    assert_eq!(
        buffer.default_record("fill_rgba").unwrap(),
        [0.5, 0.5, 0.0, 0.5]
    );
    assert_eq!(buffer.default_record("stroke_width").unwrap(), [2.0]);
    assert_eq!(
        before.default_record("fill_rgba").unwrap(),
        [1.0, 0.0, 0.0, 0.25]
    );
}

/// C-33: a family without points has a degenerate box, its position.
/// Interpolation puts that box where the path does, whatever was read
/// before (the Reference's result depends on a stale refresh flag).
#[test]
fn point_less_box_interpolates_along_the_path() {
    let mut stage = Stage::new();
    let live = stage.add(Mobject::new());
    let from = stage.add(Mobject::new());
    let to = stage.add(Mobject::new());
    stage.set_point_free_anchor(to, [4.0, 0.0, 0.0]).unwrap();
    fmn_anim::interpolate_fields(&mut stage, live, from, to, 0.25, PathFunc::Straight);
    assert_eq!(stage.get_center(live), [1.0, 0.0, 0.0]);

    let arc = PathFunc::from_path_arc(std::f64::consts::PI, [0.0, 0.0, 1.0]);
    stage.set_point_free_anchor(from, [1.0, 0.0, 0.0]).unwrap();
    stage.set_point_free_anchor(to, [-1.0, 0.0, 0.0]).unwrap();
    fmn_anim::interpolate_fields(&mut stage, live, from, to, 0.5, arc);
    let expected = arc.eval([1.0, 0.0, 0.0], [-1.0, 0.0, 0.0], 0.5);
    let center = stage.get_center(live);
    for (got, want) in center.iter().zip(expected) {
        assert!((got - want).abs() < 1e-12, "{center:?} vs {expected:?}");
    }
    assert!(
        center[1].abs() > 0.5,
        "the arc leaves the straight line: {center:?}"
    );
}

#[test]
fn interpolation_can_write_either_endpoint_through_a_live_view() {
    for output_is_target in [false, true] {
        let mut stage = Stage::new();
        let source = vmob(
            &mut stage,
            &[[0.0, 2.0, 4.0], [2.0, 4.0, 6.0]],
            [1.0, 0.0, 0.0, 0.25],
        );
        let target = vmob(
            &mut stage,
            &[[8.0, 6.0, 4.0], [6.0, 8.0, 10.0]],
            [0.0, 0.0, 1.0, 0.75],
        );
        let output = if output_is_target { target } else { source };
        let view = stage.get_mut(output).unwrap().buffer.export_view(true);
        let storage = stage.get(output).unwrap().buffer.storage_id();
        fmn_anim::interpolate_fields(&mut stage, output, source, target, 0.25, PathFunc::Straight);
        assert_eq!(stage.get(output).unwrap().buffer.storage_id(), storage);
        assert_eq!(view.read(0, "point").unwrap(), [2.0, 3.0, 4.0]);
        assert_eq!(view.read(1, "point").unwrap(), [3.0, 5.0, 7.0]);
        assert_eq!(view.read(0, "fill_rgba").unwrap(), [0.75, 0.0, 0.25, 0.375]);
        assert_eq!(view.read(1, "fill_rgba").unwrap(), [0.75, 0.0, 0.25, 0.375]);
    }
}

#[test]
fn live_interpolation_refuses_partial_world_materialization_after_layout_changes() {
    for remove_field in [false, true] {
        let mut stage = Stage::new();
        let schema = RecordSchema::new(
            &[("point", 3), ("anchor", 3), ("rgba", 4)],
            &["point"],
            &["point", "anchor"],
        )
        .unwrap();
        let mut buffer = RecordBuffer::new(schema, 2).unwrap();
        buffer.write_range("point", 0, &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        buffer.write_range("anchor", 0, &[0.0, 1.0, 0.0].repeat(2));
        let source = stage.add(Mobject::from_buffer(buffer));
        stage.shift(source, [2.0, 0.0, 0.0]);
        let target = stage.copy_family(source).unwrap();
        stage.shift(target, [8.0, 0.0, 0.0]);
        let mut animation = Transform::new(source, target).with_config(AnimConfig {
            rate_func: RateFunc::linear(),
            ..AnimConfig::default()
        });
        animation.begin(&mut stage).unwrap();
        let target = animation.target_copy().unwrap();
        let view = stage.get_mut(source).unwrap().buffer.export_view(true);
        let before = stage.get(source).unwrap().buffer.deep_clone();
        let placement = stage.placement(source).unwrap();
        let revision = stage.get(source).unwrap().buffer.revision();
        if remove_field {
            stage.get_mut(target).unwrap().buffer =
                RecordBuffer::new(RecordSchema::mobject(), 2).unwrap();
        } else {
            stage.get_mut(target).unwrap().buffer.resize(1).unwrap();
        }
        animation.interpolate(&mut stage, 0.5);
        let after = &stage.get(source).unwrap().buffer;
        assert_eq!(stage.placement(source), Some(placement));
        assert_eq!(after.revision(), revision);
        for field in ["point", "anchor", "rgba"] {
            assert!(after.column_eq(&before, field), "partial write to {field}");
            assert_eq!(view.read(0, field), before.read(0, field));
        }
    }
}
