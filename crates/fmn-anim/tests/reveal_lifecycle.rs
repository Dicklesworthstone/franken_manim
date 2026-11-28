//! Every child must be reachable, and hidden children retain no animation lifetime.
use fmn_anim::{
    AnimConfig, AnimError, Animation, RateFunc, ShowIncreasingSubsets, show_increasing_subsets,
    show_submobjects_one_by_one,
};
use fmn_mobject::{Mob, Mobject, Stage, StageError};
use std::{cell::RefCell, rc::Rc};

fn group(stage: &mut Stage, n: usize) -> (Mob, Vec<Mob>) {
    let root = stage.add(Mobject::new());
    let children = (0..n)
        .map(|i| {
            let child = stage.add(Mobject::from_points(&[[i as f64, 0.0, 0.0]]));
            let grandchild = stage.add(Mobject::from_points(&[[i as f64, 0.1, 0.0]]));
            stage.attach(child, grandchild).unwrap();
            stage.attach(root, child).unwrap();
            child
        })
        .collect();
    stage.add_to_scene(root).unwrap();
    (root, children)
}

fn config() -> AnimConfig {
    AnimConfig {
        rate_func: RateFunc::linear(),
        suspend_mobject_updating: true,
        ..AnimConfig::default()
    }
}

#[test]
fn one_by_one_reaches_each_child_including_the_only_or_last_child() {
    for n in [1, 2, 3, 7] {
        let mut stage = Stage::new();
        let (root, children) = group(&mut stage, n);
        let mut animation = show_submobjects_one_by_one(&stage, root)
            .unwrap()
            .with_config(config());
        animation.begin(&mut stage).unwrap();
        assert!(stage.get(root).unwrap().submobjects().is_empty());
        for (index, child) in children.iter().enumerate() {
            animation.interpolate(&mut stage, (index as f64 + 0.5) / n as f64);
            assert_eq!(stage.get(root).unwrap().submobjects(), &[*child]);
        }
        animation.finish(&mut stage);
        assert_eq!(stage.get(root).unwrap().submobjects(), &children[n - 1..]);
        animation.interpolate(&mut stage, -1.0);
        assert!(stage.get(root).unwrap().submobjects().is_empty());
        animation.interpolate(&mut stage, 2.0);
        assert_eq!(stage.get(root).unwrap().submobjects(), &children[n - 1..]);
    }
}

#[test]
fn hidden_members_release_animation_and_suspension_on_finish_or_abort() {
    for abort in [false, true] {
        for suspend in [false, true] {
            for final_alpha in [0.0, 0.4, 1.0] {
                let mut stage = Stage::new();
                let (root, children) = group(&mut stage, 5);
                let begun = stage.family(root);
                let mut animation =
                    show_increasing_subsets(&stage, root)
                        .unwrap()
                        .with_config(AnimConfig {
                            final_alpha_value: final_alpha,
                            suspend_mobject_updating: suspend,
                            ..config()
                        });
                animation.begin(&mut stage).unwrap();
                animation.interpolate(&mut stage, 0.4);
                let before = stage.get(root).unwrap().submobjects().to_vec();
                if abort {
                    animation.abort(&mut stage);
                } else {
                    animation.finish(&mut stage);
                }
                if abort {
                    assert_eq!(stage.get(root).unwrap().submobjects(), before);
                }
                for mob in begun {
                    assert!(
                        !stage.is_animating(mob),
                        "hidden member still animating: {mob:?}"
                    );
                    assert!(
                        !stage.is_updating_suspended(mob),
                        "hidden member still suspended: {mob:?}"
                    );
                }
                let calls = Rc::new(RefCell::new(Vec::new()));
                for child in children {
                    stage.add_to_scene(child).unwrap();
                    let calls = Rc::clone(&calls);
                    stage
                        .add_dt_updater(
                            child,
                            move |_, m, dt| calls.borrow_mut().push((m, dt)),
                            false,
                        )
                        .unwrap();
                }
                stage.update(0.25);
                assert!(!calls.borrow().is_empty());
            }
        }
    }
}

#[test]
fn cleanup_does_not_execute_hidden_updaters_or_repeat_visible_ones() {
    for abort in [false, true] {
        let mut stage = Stage::new();
        let (root, children) = group(&mut stage, 3);
        let seen = Rc::new(RefCell::new(Vec::new()));
        for &child in &children {
            let seen = Rc::clone(&seen);
            stage
                .add_dt_updater(
                    child,
                    move |_, mob, dt| seen.borrow_mut().push((mob, dt)),
                    false,
                )
                .unwrap();
        }
        let mut animation =
            show_increasing_subsets(&stage, root)
                .unwrap()
                .with_config(AnimConfig {
                    final_alpha_value: 0.4,
                    ..config()
                });
        animation.begin(&mut stage).unwrap();
        animation.interpolate(&mut stage, 0.4);
        seen.borrow_mut().clear();
        if abort {
            animation.abort(&mut stage);
        } else {
            animation.finish(&mut stage);
        }
        if abort {
            assert!(seen.borrow().is_empty());
        } else {
            assert_eq!(*seen.borrow(), vec![(children[0], 0.0)]);
        }
        for &child in &children {
            assert!(!stage.is_updating_suspended(child));
        }
    }
}

#[test]
fn an_already_suspended_reveal_is_not_resumed_by_cleanup() {
    let mut stage = Stage::new();
    let (root, _) = group(&mut stage, 3);
    let begun = stage.family(root);
    stage.suspend_updating(root, true);
    let mut animation: ShowIncreasingSubsets = show_increasing_subsets(&stage, root)
        .unwrap()
        .with_config(AnimConfig {
            final_alpha_value: 0.0,
            ..config()
        });
    animation.begin(&mut stage).unwrap();
    animation.finish(&mut stage);
    for member in begun {
        assert!(stage.is_updating_suspended(member));
        assert!(!stage.is_animating(member));
    }
}

#[test]
fn failed_reveal_rate_preserves_membership_and_never_runs_finish_updaters() {
    for one_by_one in [false, true] {
        for fail_at_finish in [false, true] {
            let mut stage = Stage::new();
            let (root, children) = group(&mut stage, 4);
            let begun = stage.family(root);
            let calls = Rc::new(RefCell::new(Vec::new()));
            for &child in &children {
                let calls = Rc::clone(&calls);
                stage
                    .add_updater(child, move |_, mob| calls.borrow_mut().push(mob), false)
                    .unwrap();
            }
            let sampler = fmn_anim::rate_table::RateSampler::new(3, Ok);
            let preparing = RateFunc::Preparing(sampler.clone());
            for alpha in [0.0, 0.5, 1.0] {
                assert_eq!(preparing.eval(alpha), alpha);
            }
            let mut animation = if one_by_one {
                show_submobjects_one_by_one(&stage, root)
            } else {
                show_increasing_subsets(&stage, root)
            }
            .unwrap()
            .with_config(AnimConfig {
                rate_func: sampler.finish().unwrap(),
                final_alpha_value: if fail_at_finish { 0.75 } else { 1.0 },
                ..config()
            });
            animation.begin(&mut stage).unwrap();
            animation.interpolate(&mut stage, 0.5);
            let visible = stage.get(root).unwrap().submobjects().to_vec();
            assert!(!visible.is_empty());
            if !fail_at_finish {
                animation.interpolate(&mut stage, 0.75);
                assert_eq!(stage.get(root).unwrap().submobjects(), visible);
            }
            animation.finish(&mut stage);
            assert!(matches!(
                animation.deferred_error(),
                Some(AnimError::UpdateFailed { .. })
            ));
            assert_eq!(stage.get(root).unwrap().submobjects(), visible);
            assert!(calls.borrow().is_empty(), "a refused finish is an abort");
            assert!(animation.freeze_interpolation().is_none());
            for member in begun {
                assert!(!stage.is_animating(member));
                assert!(!stage.is_updating_suspended(member));
            }
            animation.interpolate(&mut stage, 1.0);
            assert_eq!(stage.get(root).unwrap().submobjects(), visible);
        }
    }
}

#[test]
fn reveal_topology_errors_do_not_detach_or_silently_drop_visible_members() {
    for one_by_one in [false, true] {
        for cycle in [false, true] {
            let mut stage = Stage::new();
            let (root, children) = group(&mut stage, 4);
            let mut animation = if one_by_one {
                show_submobjects_one_by_one(&stage, root)
            } else {
                show_increasing_subsets(&stage, root)
            }
            .unwrap()
            .with_config(config());
            animation.begin(&mut stage).unwrap();
            animation.interpolate(&mut stage, 0.5);
            let hidden = children[3];
            let expected = if cycle {
                stage.attach(hidden, root).unwrap();
                StageError::CycleDetected
            } else {
                stage.delete(hidden).unwrap();
                StageError::StaleHandle
            };
            let before = stage.snapshot_bytes().unwrap();
            animation.interpolate(&mut stage, 1.0);
            assert_eq!(animation.deferred_error(), Some(AnimError::Stage(expected)));
            assert_eq!(stage.snapshot_bytes().unwrap(), before);
            animation.interpolate(&mut stage, 0.0);
            assert_eq!(stage.snapshot_bytes().unwrap(), before);
        }
    }
}

#[test]
fn nonfinite_reveal_rates_are_errors_and_new_begin_clears_the_failure() {
    for one_by_one in [false, true] {
        let mut stage = Stage::new();
        let (root, _) = group(&mut stage, 4);
        let mut animation = if one_by_one {
            show_submobjects_one_by_one(&stage, root)
        } else {
            show_increasing_subsets(&stage, root)
        }
        .unwrap()
        .with_config(AnimConfig {
            rate_func: RateFunc::Base(|alpha| if alpha > 0.5 { f64::NAN } else { alpha }),
            ..config()
        });
        animation.begin(&mut stage).unwrap();
        animation.interpolate(&mut stage, 0.5);
        let visible = stage.get(root).unwrap().submobjects().to_vec();
        animation.interpolate(&mut stage, 0.75);
        assert!(matches!(
            animation.deferred_error(),
            Some(AnimError::InvalidPath(_))
        ));
        assert_eq!(stage.get(root).unwrap().submobjects(), visible);
        animation.finish(&mut stage);
        assert_eq!(stage.get(root).unwrap().submobjects(), visible);
        animation.state_mut().config.rate_func = RateFunc::linear();
        animation.begin(&mut stage).unwrap();
        assert!(animation.deferred_error().is_none());
        animation.finish(&mut stage);
        assert!(animation.deferred_error().is_none());
    }
}
