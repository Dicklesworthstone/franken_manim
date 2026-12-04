//! Prepared native succession phases for the existing frame-worker pipeline.
//!
//! This is deliberately separate from Succession's generic effect signature.
//! Sequentially nested successions share a bounded tree of prepared phases.
//! Unknown lifecycles, concurrent eager groups containing successions,
//! reversing outer rates, live views, updaters and callback-owned rates retain
//! serial playback. A private arena prepares only checked concrete native
//! carriers; workers receive snapshots and existing frozen interpolation,
//! never begin/finish hooks or trait objects.

use std::any::Any;

use fmn_mobject::{FrozenRenderState, Stage};

use super::{FrozenAnimation, freeze_animations};
use crate::animation::check_animation_error;
use crate::composition::CompositionTiming;
use crate::continuation::{clone_for_native_preparation, native_preparation_supported};
use crate::{AnimError, Animation, FramePosition, RationalTime, Succession};

const MAX_PHASES: usize = 32;
const MAX_DEPTH: usize = 32;

// Complete the structural proof before cloning or privately beginning any
// member. Only the first-child spine is begun on the real owner. Eager leaves
// keep their existing concrete-type, depth, rate and node-count checks; they
// cannot hide a concurrent Succession that would replace a sibling's state.
fn tree_supported(
    succession: &Succession,
    begun: bool,
    depth: usize,
    remaining: &mut usize,
) -> bool {
    if depth > MAX_DEPTH || !succession.native_frame_state_supported(begun) {
        return false;
    }
    succession
        .animations()
        .iter()
        .enumerate()
        .all(|(index, child)| {
            if let Some(nested) = (child.as_ref() as &dyn Any).downcast_ref::<Succession>() {
                tree_supported(nested, begun && index == 0, depth + 1, remaining)
            } else if *remaining == 0 {
                false
            } else {
                *remaining -= 1;
                native_preparation_supported(child.as_ref())
            }
        })
}

// Called only after the whole tree passed tree_supported. Preserve prepared
// histories as content-only copies; the clone never starts an owner lifetime.
fn clone_member(animation: &dyn Animation) -> Option<Box<dyn Animation>> {
    if let Some(succession) = (animation as &dyn Any).downcast_ref::<Succession>() {
        let children = succession
            .animations()
            .iter()
            .map(|child| clone_member(child.as_ref()))
            .collect::<Option<Vec<_>>>()?;
        Some(Box::new(succession.clone_for_native_frames(children)))
    } else {
        clone_for_native_preparation(animation)
    }
}

fn candidate<'a>(stage: &Stage, animations: &'a [Box<dyn Animation>]) -> Option<&'a Succession> {
    let [animation] = animations else {
        return None;
    };
    let succession = (animation.as_ref() as &dyn Any).downcast_ref::<Succession>()?;
    let mut remaining = MAX_PHASES;
    if !tree_supported(succession, true, 0, &mut remaining)
        || stage.updater_error().is_some()
        || stage.has_rollback_identity_history()
        || !crate::classify_wait(stage, false).is_pure()
    {
        return None;
    }
    // All dynamic types were checked before these recursive trait accessors.
    // Unrooted targets and future members matter as much as the visible roots.
    for root in stage
        .roots()
        .iter()
        .copied()
        .chain(succession.all_mobjects())
        .chain(succession.preflight_mobjects())
    {
        if !stage.contains(root) || stage.has_updaters_in_family(root) {
            return None;
        }
        for mob in stage.family(root) {
            if stage.get(mob)?.buffer.live_view_count() != 0 {
                return None;
            }
        }
    }
    Some(succession)
}

/// Whether retaining this begin snapshot can serve a closed native program.
/// This grants no generic Timeline/reconstruct_pure_frame purity.
pub(crate) fn can_freeze_succession(stage: &Stage, animations: &[Box<dyn Animation>]) -> bool {
    candidate(stage, animations).is_some()
}

enum Phase {
    Eager {
        begin: FrozenRenderState,
        animation: Box<FrozenAnimation>,
    },
    Sequence(Box<FrozenSuccession>),
}

#[derive(Clone, Copy)]
enum Sample<'a> {
    Alpha(f64),
    Frame(f64, u32),
    Position(&'a FramePosition, u32),
}

impl Phase {
    fn materialize(&self, sample: Sample<'_>) -> Result<Stage, AnimError> {
        let (begin, animation) = match self {
            Self::Eager { begin, animation } => (begin, animation),
            Self::Sequence(sequence) => return sequence.materialize_sample(sample),
        };
        let mut stage = begin.clone().materialize();
        match sample {
            Sample::Alpha(alpha) => animation.interpolate_alpha(&mut stage, alpha)?,
            Sample::Frame(frame, fps) => animation.interpolate_at_frame(&mut stage, frame, fps)?,
            Sample::Position(position, fps) => {
                animation.interpolate_at_position(&mut stage, position, fps)?;
            }
        }
        if let Some(error) = animation.rate_error() {
            return Err(error);
        }
        Ok(stage)
    }
}

/// At most 32 eager-leaf snapshots across the entire sequential tree,
/// independent of frame count. Sequence nodes retain timing only.
pub(super) struct FrozenSuccession {
    timing: CompositionTiming,
    phases: Vec<Phase>,
}

impl FrozenSuccession {
    pub(super) fn compile(stage: &Stage, animations: &[Box<dyn Animation>]) -> Option<Self> {
        let succession = candidate(stage, animations)?;
        Self::compile_prepared(stage, succession)
    }

    fn compile_prepared(stage: &Stage, succession: &Succession) -> Option<Self> {
        if !succession.native_frame_state_supported(true) {
            return None;
        }
        let timing = succession.composition_timing()?;
        // Complete the concrete-type proof for the whole tree BEFORE the
        // first private lifecycle. Cloning itself invokes no authored hook.
        let mut members = succession
            .animations()
            .iter()
            .map(|animation| clone_member(animation.as_ref()))
            .collect::<Option<Vec<_>>>()?;
        let mut working = stage.freeze_render_state().materialize();
        let count = members.len();
        let mut phases = Vec::with_capacity(count);
        for (index, animation) in members.iter_mut().enumerate() {
            // The first member has already begun on the real owner. Later
            // members begin against exactly the predecessor's finish state,
            // including its own final_alpha_value and family alignment.
            if index != 0 {
                animation.begin(&mut working).ok()?;
            }
            check_animation_error(&working, animation.as_ref()).ok()?;
            if let Some(nested) = (animation.as_ref() as &dyn Any).downcast_ref::<Succession>() {
                // Each recursive preparation owns an isolated arena. The
                // caller's member and begin state remain paired for finish,
                // even when a nested final alpha lands before its last phase.
                phases.push(Phase::Sequence(Box::new(Self::compile_prepared(
                    &working, nested,
                )?)));
            } else {
                let mut frozen =
                    freeze_animations(&working, std::slice::from_ref(animation)).ok()?;
                phases.push(Phase::Eager {
                    begin: working.freeze_render_state(),
                    animation: Box::new(frozen.pop()?),
                });
            }
            if index + 1 != count {
                animation.finish(&mut working);
                check_animation_error(&working, animation.as_ref()).ok()?;
            }
        }
        Some(Self { timing, phases })
    }

    pub(super) fn materialize(&self, time: RationalTime) -> Result<Stage, AnimError> {
        if self.timing.uses_exact_positions() {
            self.materialize_sample(Sample::Position(
                &FramePosition::from_frame(time.frames()),
                time.fps(),
            ))
        } else {
            self.materialize_sample(Sample::Frame(time.frames() as f64, time.fps()))
        }
    }

    fn materialize_sample(&self, sample: Sample<'_>) -> Result<Stage, AnimError> {
        if self.timing.uses_exact_positions() {
            let (position, fps) = match sample {
                Sample::Alpha(alpha) => self.timing.exact_position_at_alpha(alpha)?,
                Sample::Frame(frame, fps) => (
                    self.timing.position_at_position(
                        &FramePosition::from_f64(frame).map_err(AnimError::Clock)?,
                        fps,
                    )?,
                    fps,
                ),
                Sample::Position(position, fps) => {
                    (self.timing.position_at_position(position, fps)?, fps)
                }
            };
            return self.materialize_exact(&position, fps);
        }
        let (position, fps) = match sample {
            Sample::Alpha(alpha) => (self.timing.position_at_alpha(alpha), None),
            Sample::Frame(frame, fps) => (self.timing.position_at_frame(frame, fps), Some(fps)),
            Sample::Position(position, fps) => (
                self.timing.position_at_frame(position.to_f64(), fps),
                Some(fps),
            ),
        };
        self.materialize_float(position, fps)
    }

    fn materialize_exact(&self, position: &FramePosition, fps: u32) -> Result<Stage, AnimError> {
        let position = self.timing.clamp_position(position)?;
        let index = self
            .timing
            .member_at_position(&position)?
            .ok_or(AnimError::EmptyComposition)?;
        if let Some(local) = self.timing.interior_frame_at_position(index, &position)? {
            self.phases[index].materialize(Sample::Position(&local, fps))
        } else {
            self.phases[index].materialize(Sample::Alpha(
                self.timing.sub_alpha_at_position(index, &position)?,
            ))
        }
    }

    fn materialize_float(&self, position: f64, fps: Option<u32>) -> Result<Stage, AnimError> {
        let position = crate::animation::clip(position, 0.0, self.timing.max_end());
        // Same latest-started-member rule as Succession, including overlaps,
        // gaps, zero-duration members and multiple boundaries in one sample.
        let mut index = 0;
        for (member, interval) in self.timing.intervals().iter().enumerate() {
            if position >= interval.start {
                index = member;
            }
        }
        let interval = self.timing.intervals()[index];
        if let Some(fps) = fps.filter(|_| self.timing.is_frame_native())
            && let Some(local) = interval.interior_frame(position)
        {
            self.phases[index].materialize(Sample::Frame(local, fps))
        } else {
            self.phases[index].materialize(Sample::Alpha(interval.sub_alpha(position)))
        }
    }
}
