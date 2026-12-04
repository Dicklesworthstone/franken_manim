//! Durable continuations for prepared, closed native plays.
//!
//! A continuation owns data describing interpolation AND the remaining native
//! lifecycle. Interpolation purity alone is insufficient: a user wrapper may
//! delegate interpolation while adding an effectful finish hook. Actual dynamic
//! types are checked through Any; callbacks and unknown rates fall back.
//! Closed compositions retain their nested lifecycle, including the bounded
//! content history and future native recipes of just-in-time Successions.
//! Stage contents live in the enclosing SceneState, whose identity the caller
//! must bind to this document. Handles rebind only after that state is restored.

use std::any::Any;
use std::fmt;
use std::sync::Arc;

use fmn_hash::{Limits, Reader, Schema, SerialError, UnknownPolicy, Writer};
use fmn_mobject::path_sampling::PathObservation;
use fmn_mobject::{FamilyCheckpoint, Mob, PersistError, Snapshot, Stage};

use crate::composition::{
    ContinuationPhase, GroupContinuationControls, MemberCheckpoint, MemberPlayback,
    SuccessionContinuation,
};
use crate::creation::{IntRound, PartialGeometry};
use crate::transform::TargetPrep;
use crate::transform_matching::MatchingFamilyRow;
use crate::{
    AnimConfig, AnimError, AnimState, Animation, AnimationGroup, DrawBorderThenFill, FadeTransform,
    FramePosition, MethodAnimation, MoveAlongPath, OpenSegment, PathFunc, RateFunc,
    RationalFrameClock, RevealBounds, Rotating, ShowIncreasingSubsets, ShowPartial, Succession,
    Transform, TransformMatchingParts, VFade, VShowPassingFlash, WiggleOutThenIn,
};

// Minor 4 adds captured path motion and crossfade lifecycle carriers;
// minor 5 adds exact prepared rate tables. Existing payload layouts and emitted
// minor versions stay unchanged for older carrier/rate trees. Minor 6 adds
// shape matching's eager group plus its original-target replacement lifecycle.
// Minor 7 carries mixed fresh/prepared/finished native lifetimes plus a
// Succession's original content checkpoints and exact playback cursor.
// Minor 8 adds live path motion's source handle to that serial lifecycle.
// Its current incremental pose lives in the enclosing Stage snapshot.
const SCHEMA: Schema = Schema::new(*b"FMPC", 1, 1, 8);
// Declaration minor 6 binds untouched future successions and shape matching.
// Keep declaration identity unchanged when admitting prepared Successions.
const DECLARATION_SCHEMA: Schema = Schema::new(*b"FMPC", 2, 1, 8);
const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_ITEMS: usize = 1_000_000;
const MAX_RATE_DEPTH: usize = 32;
const MAX_NATIVE_DEPTH: usize = 32;

/// A malformed, resource-bounded or semantically invalid native continuation.
#[derive(Debug)]
pub enum Error {
    /// Versioned document framing or allocation failure.
    Serial(SerialError),
    /// Existing animation or rational-clock validation failure.
    Animation(AnimError),
    /// A nested content checkpoint or validation context could not be read.
    Persistence(PersistError),
    /// The document is inconsistent with its prepared native state.
    Invalid(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Serial(error) => write!(f, "play continuation: {error}"),
            Self::Animation(error) => write!(f, "play continuation: {error}"),
            Self::Persistence(error) => write!(f, "play continuation: {error}"),
            Self::Invalid(reason) => write!(f, "invalid play continuation: {reason}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Serial(error) => Some(error),
            Self::Animation(error) => Some(error),
            Self::Persistence(error) => Some(error),
            Self::Invalid(_) => None,
        }
    }
}

impl From<SerialError> for Error {
    fn from(value: SerialError) -> Self {
        Self::Serial(value)
    }
}

impl From<AnimError> for Error {
    fn from(value: AnimError) -> Self {
        Self::Animation(value)
    }
}

impl From<PersistError> for Error {
    fn from(value: PersistError) -> Self {
        Self::Persistence(value)
    }
}

/// Timing overrides read without executing a factory or animation hook.
#[derive(Clone, Copy, Default)]
pub struct DeclarationOverrides<'a> {
    /// Optional second-based duration.
    pub run_time: Option<f64>,
    /// Optional exact frame duration.
    pub run_time_frames: Option<u64>,
    /// Optional closed rate function.
    pub rate_func: Option<&'a RateFunc>,
    /// Optional family lag.
    pub lag_ratio: Option<f64>,
}

fn limits(max_bytes: usize) -> Limits {
    let max_bytes = max_bytes.min(MAX_BYTES);
    Limits {
        max_total: max_bytes,
        max_field: max_bytes,
    }
}

// MethodAnimation delegates its complete lifecycle to Transform, so it uses
// the existing Transform wire carrier. This exact-type check deliberately does
// not admit user wrappers through their interpolation or effect trait hooks.
fn native_transform(animation: &dyn Animation) -> Option<&Transform> {
    let any: &dyn Any = animation;
    any.downcast_ref::<Transform>().or_else(|| {
        any.downcast_ref::<MethodAnimation>()
            .map(MethodAnimation::continuation_transform)
    })
}

fn native_kind(animation: &dyn Animation) -> Option<u8> {
    let any: &dyn Any = animation;
    if native_transform(animation).is_some() {
        Some(1)
    } else if any.is::<Rotating>() {
        Some(2)
    } else if any.is::<VFade>() {
        Some(3)
    } else if any.is::<ShowPartial>() {
        Some(4)
    } else if any.is::<DrawBorderThenFill>() {
        Some(5)
    } else if any.is::<AnimationGroup>() {
        Some(6)
    } else if any.is::<ShowIncreasingSubsets>() {
        Some(7)
    } else if any.is::<WiggleOutThenIn>() {
        Some(8)
    } else if any.is::<VShowPassingFlash>() {
        Some(9)
    } else if let Some(motion) = any.downcast_ref::<MoveAlongPath>() {
        Some(if motion.live_path().is_some() { 14 } else { 10 })
    } else if any.is::<FadeTransform>() {
        Some(11)
    } else if any.is::<TransformMatchingParts>() {
        Some(13)
    } else {
        None
    }
}

// Declaration identity is a separate capability from resuming a prepared
// lifecycle or running private native-frame preparation. Prepared Succession
// trees are admitted only by the closed lifecycle path below.
fn declaration_kind(animation: &dyn Animation) -> Option<u8> {
    native_kind(animation).or_else(|| {
        let any = animation as &dyn Any;
        if any.is::<Succession>() {
            Some(12)
        } else {
            None
        }
    })
}

fn native_group(animation: &dyn Animation) -> Option<&AnimationGroup> {
    let any = animation as &dyn Any;
    any.downcast_ref::<AnimationGroup>().or_else(|| {
        any.downcast_ref::<TransformMatchingParts>()
            .map(TransformMatchingParts::declaration_group)
    })
}

fn declaration_composition(
    animation: &dyn Animation,
) -> Option<(GroupContinuationControls, &[Box<dyn Animation>])> {
    let any = animation as &dyn Any;
    if let Some(group) = any.downcast_ref::<AnimationGroup>() {
        Some((group.continuation_controls(), group.animations()))
    } else if let Some(succession) = any.downcast_ref::<Succession>() {
        Some((succession.declaration_controls(), succession.animations()))
    } else if let Some(matching) = any.downcast_ref::<TransformMatchingParts>() {
        let group = matching.declaration_group();
        Some((group.continuation_controls(), group.animations()))
    } else {
        None
    }
}

fn clone_declaration(animation: &dyn Animation) -> Option<Box<dyn Animation>> {
    let Some((_, children)) = declaration_composition(animation) else {
        return clone_native(animation);
    };
    let children = children
        .iter()
        .map(|child| clone_declaration(child.as_ref()))
        .collect::<Option<Vec<_>>>()?;
    let any = animation as &dyn Any;
    if let Some(group) = any.downcast_ref::<AnimationGroup>() {
        Some(Box::new(group.clone_for_continuation(children)))
    } else if let Some(succession) = any.downcast_ref::<Succession>() {
        Some(Box::new(succession.clone_for_declaration(children)))
    } else {
        any.downcast_ref::<TransformMatchingParts>()
            .map(|matching| {
                Box::new(matching.clone_for_declaration(children)) as Box<dyn Animation>
            })
    }
}

fn clone_native(animation: &dyn Animation) -> Option<Box<dyn Animation>> {
    let any: &dyn Any = animation;
    if let Some(value) = native_transform(animation) {
        Some(Box::new(value.clone()))
    } else if let Some(value) = any.downcast_ref::<Rotating>() {
        Some(Box::new(value.clone()))
    } else if let Some(value) = any.downcast_ref::<VFade>() {
        Some(Box::new(value.clone()))
    } else if let Some(value) = any.downcast_ref::<ShowPartial>() {
        Some(Box::new(value.clone()))
    } else if let Some(value) = any.downcast_ref::<DrawBorderThenFill>() {
        Some(Box::new(value.clone()))
    } else if let Some(value) = any.downcast_ref::<ShowIncreasingSubsets>() {
        Some(Box::new(value.clone()))
    } else if let Some(value) = any.downcast_ref::<WiggleOutThenIn>() {
        Some(Box::new(value.clone()))
    } else if let Some(value) = any.downcast_ref::<VShowPassingFlash>() {
        Some(Box::new(value.clone()))
    } else if let Some(value) = any.downcast_ref::<MoveAlongPath>() {
        Some(Box::new(value.clone()))
    } else if let Some(value) = any.downcast_ref::<FadeTransform>() {
        Some(Box::new(value.clone()))
    } else if let Some(value) = any.downcast_ref::<AnimationGroup>() {
        let children = value
            .animations()
            .iter()
            .map(|child| clone_native(child.as_ref()))
            .collect::<Option<Vec<_>>>()?;
        Some(Box::new(value.clone_for_continuation(children)))
    } else if let Some(value) = any.downcast_ref::<TransformMatchingParts>() {
        let children = value
            .animations()
            .iter()
            .map(|child| clone_native(child.as_ref()))
            .collect::<Option<Vec<_>>>()?;
        Some(Box::new(value.clone_for_continuation(children)))
    } else {
        None
    }
}

/// Prove that isolated preparation can only execute engine-owned code.
/// A pure interpolation signature alone does not constrain begin or finish.
pub(crate) fn native_preparation_supported(animation: &dyn Animation) -> bool {
    fn rate_supported(rate: &RateFunc, depth: usize) -> bool {
        if depth > MAX_RATE_DEPTH {
            return false;
        }
        match rate {
            RateFunc::Catalog(_) => true,
            RateFunc::Base(function) => fmn_core::rate::tag_of(*function).is_some(),
            RateFunc::Sampled(values) => {
                values.len() <= MAX_ITEMS && values.iter().all(|value| value.is_finite())
            }
            RateFunc::Squish { inner, a, b } => {
                a.is_finite() && b.is_finite() && rate_supported(inner, depth + 1)
            }
            RateFunc::Scaled { inner, proportion } => {
                proportion.is_finite() && rate_supported(inner, depth + 1)
            }
            // A missing Exact lookup writes a shared failure into its table.
            // Private preparation must never poison the owner's fallback.
            RateFunc::Exact(_) | RateFunc::Preparing(_) => false,
        }
    }

    fn supported(animation: &dyn Animation, depth: usize, remaining: &mut usize) -> bool {
        let any: &dyn Any = animation;
        if depth > MAX_NATIVE_DEPTH
            || *remaining == 0
            || native_kind(animation).is_none()
            // Durable resume never replays matching's setup/cleanup. It does
            // not authorize executing those hooks during private preparation.
            || any.is::<TransformMatchingParts>()
        {
            return false;
        }
        *remaining -= 1;
        // Only invoke trait accessors after checking the actual dynamic type.
        let config = &animation.state().config;
        if !config_supported(config) || !rate_supported(&config.rate_func, 0) {
            return false;
        }
        if let Some(motion) = any.downcast_ref::<MoveAlongPath>()
            && !motion.captured_path().is_some_and(captured_path_valid)
        {
            return false;
        }
        if let Some(group) = any.downcast_ref::<AnimationGroup>() {
            group_controls_supported(group.continuation_controls())
                && group
                    .animations()
                    .iter()
                    .all(|child| supported(child.as_ref(), depth + 1, remaining))
        } else {
            true
        }
    }
    supported(animation, 0, &mut 256)
}

/// Clone a completely checked native tree without invoking lifecycle hooks.
/// The caller must separately exclude live views and updater-owned inputs.
pub(crate) fn clone_for_native_preparation(
    animation: &dyn Animation,
) -> Option<Box<dyn Animation>> {
    if !native_preparation_supported(animation) {
        return None;
    }
    let any: &dyn Any = animation;
    if let Some(value) = any.downcast_ref::<crate::MethodAnimation>() {
        Some(Box::new(value.clone()))
    } else if let Some(group) = any.downcast_ref::<AnimationGroup>() {
        let children = group
            .animations()
            .iter()
            .map(|child| clone_for_native_preparation(child.as_ref()))
            .collect::<Option<Vec<_>>>()?;
        Some(Box::new(group.clone_for_continuation(children)))
    } else {
        clone_native(animation)
    }
}

fn rate_supported(rate: &RateFunc, depth: usize) -> bool {
    if depth > MAX_RATE_DEPTH {
        return false;
    }
    match rate {
        RateFunc::Catalog(_) => true,
        RateFunc::Base(function) => fmn_core::rate::tag_of(*function).is_some(),
        RateFunc::Sampled(values) => {
            values.len() <= MAX_ITEMS && values.iter().all(|v| v.is_finite())
        }
        RateFunc::Squish { inner, a, b } => {
            a.is_finite() && b.is_finite() && rate_supported(inner, depth + 1)
        }
        RateFunc::Scaled { inner, proportion } => {
            proportion.is_finite() && rate_supported(inner, depth + 1)
        }
        RateFunc::Exact(values) => values.len() <= MAX_ITEMS && values.error().is_none(),
        RateFunc::Preparing(_) => false,
    }
}

fn config_supported(config: &AnimConfig) -> bool {
    config.run_time.is_finite()
        && config.lag_ratio.is_finite()
        && config.final_alpha_value.is_finite()
        && config
            .time_span
            .is_none_or(|(start, end)| start.is_finite() && end.is_finite())
        && rate_supported(&config.rate_func, 0)
}

fn group_controls_supported(controls: GroupContinuationControls) -> bool {
    controls.layout_lag_ratio.is_finite()
        && controls.duration_scale.is_finite()
        && controls.duration_scale >= 0.0
        && controls.timing_run_time.is_finite()
}

// Complete this bounded, concrete-type walk before invoking any trait hook.
// A group may contain an arbitrary user wrapper, including a wrapper that
// advertises pure interpolation but adds effects to begin or finish.
fn native_tree_supported(animation: &dyn Animation, depth: usize, remaining: &mut usize) -> bool {
    if depth > MAX_NATIVE_DEPTH || *remaining == 0 || native_kind(animation).is_none() {
        return false;
    }
    *remaining -= 1;
    if !config_supported(&animation.state().config) {
        return false;
    }
    if let Some(motion) = (animation as &dyn Any).downcast_ref::<MoveAlongPath>()
        && !motion.captured_path().is_some_and(captured_path_valid)
    {
        return false;
    }
    if let Some(group) = native_group(animation) {
        group_controls_supported(group.continuation_controls())
            && group
                .animations()
                .iter()
                .all(|child| native_tree_supported(child.as_ref(), depth + 1, remaining))
    } else {
        true
    }
}

fn native_play_supported(animations: &[Box<dyn Animation>]) -> bool {
    let mut remaining = MAX_ITEMS;
    animations
        .iter()
        .all(|animation| native_tree_supported(animation.as_ref(), 0, &mut remaining))
}

// This admission is deliberately independent of AnimationSignature and of
// isolated native frame preparation. Succession remains unclassified there.
fn closed_tree_supported(animation: &dyn Animation, depth: usize, remaining: &mut usize) -> bool {
    if depth > MAX_NATIVE_DEPTH || *remaining == 0 || declaration_kind(animation).is_none() {
        return false;
    }
    *remaining -= 1;
    if !config_supported(&animation.state().config) {
        return false;
    }
    if let Some(motion) = (animation as &dyn Any).downcast_ref::<MoveAlongPath>()
        && !motion_source_supported(motion)
    {
        return false;
    }
    declaration_composition(animation).is_none_or(|(controls, children)| {
        group_controls_supported(controls)
            && children
                .iter()
                .all(|child| closed_tree_supported(child.as_ref(), depth + 1, remaining))
    })
}

/// Whether a consumed native play can reclaim its begin-time family copies.
///
/// The complete animation tree must use known native lifecycles and closed
/// rates, and no scene or animation input family may contain an updater. This
/// check deliberately includes suspended updaters and the authored inputs of
/// future Succession members. Unknown wrappers are refused before invoking
/// their trait hooks, regardless of their advertised interpolation purity.
///
/// The caller must separately exclude host callbacks and keep the temporary
/// family scope alive through the entire play, including finish and cleanup.
/// A child finishing inside a reversing Succession may still be replayed.
#[must_use]
pub fn temporary_families_supported(stage: &Stage, animations: &[Box<dyn Animation>]) -> bool {
    let mut remaining = MAX_ITEMS;
    if !animations
        .iter()
        .all(|animation| closed_tree_supported(animation.as_ref(), 0, &mut remaining))
    {
        return false;
    }

    fn family_supported(stage: &Stage, mob: Mob) -> bool {
        stage.contains(mob) && stage.family_updater_kinds(mob) == (0, 0)
    }

    // Only reached after the complete exact-type and resource-bounded proof.
    // A composition's interpolation inventory need not include its children's
    // authored targets or already prepared starting copies, so recurse too.
    fn inputs_supported(stage: &Stage, animation: &dyn Animation) -> bool {
        animation
            .all_mobjects()
            .into_iter()
            .chain(animation.preflight_mobjects())
            .all(|mob| family_supported(stage, mob))
            && declaration_composition(animation).is_none_or(|(_, children)| {
                children
                    .iter()
                    .all(|child| inputs_supported(stage, child.as_ref()))
            })
    }

    stage
        .roots()
        .iter()
        .all(|&root| family_supported(stage, root))
        && animations
            .iter()
            .all(|animation| inputs_supported(stage, animation.as_ref()))
}

fn requires_closed_lifecycle(animation: &dyn Animation) -> bool {
    let any = animation as &dyn Any;
    any.is::<Succession>()
        || any
            .downcast_ref::<MoveAlongPath>()
            .is_some_and(|motion| motion.live_path().is_some())
        || declaration_composition(animation).is_some_and(|(_, children)| {
            children
                .iter()
                .any(|child| requires_closed_lifecycle(child.as_ref()))
        })
}

fn closed_effects_supported(purity: &crate::purity::Purity) -> bool {
    match purity {
        crate::purity::Purity::Pure => true,
        crate::purity::Purity::Stateful(effects) => effects
            .iter()
            .all(|effect| *effect == crate::purity::ImpureEffect::UnclassifiedAnimation),
    }
}

fn declaration_tree_supported(
    animation: &dyn Animation,
    depth: usize,
    remaining: &mut usize,
) -> bool {
    if depth > MAX_NATIVE_DEPTH || *remaining == 0 || declaration_kind(animation).is_none() {
        return false;
    }
    *remaining -= 1;
    if !config_supported(&animation.state().config) {
        return false;
    }
    let any = animation as &dyn Any;
    if let Some(motion) = any.downcast_ref::<MoveAlongPath>()
        && !motion_source_supported(motion)
    {
        return false;
    }
    if let Some((controls, children)) = declaration_composition(animation) {
        if !group_controls_supported(controls)
            || !children
                .iter()
                .all(|child| declaration_tree_supported(child.as_ref(), depth + 1, remaining))
        {
            return false;
        }
        // Complete the exact-type walk before the recursive freshness probe.
        // An arbitrary child must never get a chance to run its trait hooks.
        if (any.is::<Succession>() || any.is::<TransformMatchingParts>())
            && !declaration_is_fresh(animation)
        {
            return false;
        }
    }
    true
}

fn declaration_play_supported(animations: &[Box<dyn Animation>]) -> bool {
    let mut remaining = MAX_ITEMS;
    animations
        .iter()
        .all(|animation| declaration_tree_supported(animation.as_ref(), 0, &mut remaining))
}

// Run only after declaration admission and allocation charges. Matching's
// original graph is an authored plan; an earlier play may temporarily change
// the live family's shape before the future matching animation begins.
fn declaration_stage_valid(stage: &Stage, animation: &dyn Animation) -> bool {
    if let Some(matching) = (animation as &dyn Any).downcast_ref::<TransformMatchingParts>()
        && !matching.declaration_families_valid(stage)
    {
        return false;
    }
    declaration_composition(animation).is_none_or(|(_, children)| {
        children
            .iter()
            .all(|child| declaration_stage_valid(stage, child.as_ref()))
    })
}

// Call only after rate_supported has bounded every nested combinator.
fn rate_minor(rate: &RateFunc) -> u16 {
    match rate {
        RateFunc::Exact(_) => 5,
        RateFunc::Squish { inner, .. } | RateFunc::Scaled { inner, .. } => rate_minor(inner),
        _ => 2,
    }
}

// Call only after native or declaration admission has bounded the concrete tree.
fn carrier_minor(animation: &dyn Animation) -> u16 {
    let own_rate = rate_minor(&animation.state().config.rate_func);
    let carrier = if let Some((_, children)) = declaration_composition(animation) {
        let minimum = if matches!(declaration_kind(animation), Some(12 | 13)) {
            6
        } else {
            2
        };
        children
            .iter()
            .map(|child| carrier_minor(child.as_ref()))
            .max()
            .unwrap_or(2)
            .max(minimum)
    } else {
        match native_kind(animation) {
            Some(14) => 8,
            Some(10 | 11) => 4,
            Some(7..=9) => 3,
            _ => 2,
        }
    };
    own_rate.max(carrier)
}

fn emission_schema(schema: Schema, animations: &[Box<dyn Animation>]) -> Schema {
    Schema {
        minor: animations
            .iter()
            .map(|animation| carrier_minor(animation.as_ref()))
            .max()
            .unwrap_or(2),
        ..schema
    }
}

fn native_parameters_valid(stage: &Stage, animation: &dyn Animation) -> bool {
    let any: &dyn Any = animation;
    if let Some(value) = native_transform(animation) {
        value.path.validate().is_ok()
    } else if let Some(value) = any.downcast_ref::<Rotating>() {
        value.angle.is_finite()
            && value.axis.iter().all(|value| value.is_finite())
            && value
                .about_point
                .is_none_or(|point| point.iter().all(|value| value.is_finite()))
            && value
                .about_edge
                .is_none_or(|edge| edge.iter().all(|value| value.is_finite()))
    } else if let Some(value) = any.downcast_ref::<VFade>() {
        value
            .validate_geometry(stage, value.state.mobject())
            .is_ok()
            && value
                .state
                .starting_mobject()
                .is_some_and(|starting| value.validate_geometry(stage, starting).is_ok())
    } else if let Some(value) = any.downcast_ref::<ShowPartial>() {
        let finite_bounds = match value.bounds {
            RevealBounds::Creation => true,
            RevealBounds::PassingFlash { time_width } => time_width.is_finite(),
        };
        finite_bounds
            && value
                .validate_geometry(stage, value.state.mobject())
                .is_ok()
            && value
                .state
                .starting_mobject()
                .is_some_and(|starting| value.validate_geometry(stage, starting).is_ok())
    } else if let Some(value) = any.downcast_ref::<DrawBorderThenFill>() {
        if !border_parameters_valid(value)
            || value.outline.is_none()
            || value.crossed.len() > value.state.families().len()
        {
            return false;
        }
        let reveal = ShowPartial::new(value.state.mobject(), RevealBounds::Creation);
        if value
            .all_mobjects()
            .into_iter()
            .any(|mob| reveal.validate_geometry(stage, mob).is_err())
        {
            return false;
        }
        // This is an unordered phase set. Reversing a rate curve removes and
        // later re-adds members, so insertion order is not a family invariant.
        // Sort bounded copies to avoid quadratic validation on long text.
        let mut crossed = value.crossed.clone();
        if crossed
            .iter()
            .any(|&mob| stage.snapshot_handle(mob).is_none())
        {
            return false;
        }
        crossed.sort_unstable_by_key(|&mob| stage.snapshot_handle(mob));
        if crossed.windows(2).any(|pair| pair[0] == pair[1]) {
            return false;
        }
        let mut family = stage.family(value.state.mobject());
        family.sort_unstable_by_key(|&mob| stage.snapshot_handle(mob));
        crossed.iter().all(|&mob| {
            family
                .binary_search_by_key(&stage.snapshot_handle(mob), |&member| {
                    stage.snapshot_handle(member)
                })
                .is_ok()
        })
    } else if let Some(value) = any.downcast_ref::<ShowIncreasingSubsets>() {
        subsets_parameters_valid(stage, value)
    } else if let Some(value) = any.downcast_ref::<WiggleOutThenIn>() {
        wiggle_parameters_valid(value)
    } else if let Some(value) = any.downcast_ref::<VShowPassingFlash>() {
        flash_parameters_valid(value) && flash_profiles_valid(stage, value)
    } else if let Some(value) = any.downcast_ref::<MoveAlongPath>() {
        value.captured_path().is_some_and(captured_path_valid)
            || value.live_path().is_some_and(|path| stage.contains(path))
    } else if let Some(value) = any.downcast_ref::<FadeTransform>() {
        fade_parameters_valid(stage, value)
    } else {
        false
    }
}

fn motion_source_supported(motion: &MoveAlongPath) -> bool {
    motion.captured_path().is_some_and(captured_path_valid) || motion.live_path().is_some()
}

fn captured_path_valid(path: &PathObservation) -> bool {
    path.point_count() > 0
        && path.point_count() <= MAX_ITEMS
        && path
            .world_points()
            .iter()
            .flatten()
            .all(|value| value.is_finite())
        && path.total_length().is_finite()
        && path.total_length() >= 0.0
}

fn fade_source(stage: &Stage, value: &FadeTransform) -> Option<Mob> {
    let children = stage.get(value.state.mobject())?.submobjects();
    let [source, _] = children else {
        return None;
    };
    Some(*source)
}

fn fade_parameters_valid(stage: &Stage, value: &FadeTransform) -> bool {
    let Some(source) = fade_source(stage, value) else {
        return false;
    };
    let Some(saved) = stage.saved_state(source) else {
        return false;
    };
    value.dim_to_match < 3
        && saved != source
        && stage.contains(saved)
        && stage.contains(value.to_add_on_completion)
        && [value.state.starting_mobject(), value.ending]
            .into_iter()
            .all(|mob| {
                mob.and_then(|mob| stage.get(mob))
                    .is_some_and(|entry| entry.submobjects().len() == 2)
            })
}

// A reveal intentionally detaches members from its live root. Validate the
// complete begin family through the immutable starting copy, not the currently
// visible prefix. Hidden descendants still own lifetime flags and may reappear.
fn subsets_parameters_valid(stage: &Stage, value: &ShowIncreasingSubsets) -> bool {
    let state = &value.state;
    let Some(starting) = state.starting_mobject() else {
        return false;
    };
    let family = stage.family(starting);
    let rows = state.families();
    if rows.len() != family.len()
        || rows
            .first()
            .is_none_or(|row| row.as_slice() != [state.mobject(), starting])
        || rows.iter().zip(&family).any(|(row, &member)| {
            row.len() != 2
                || row[1] != member
                || !stage.contains(row[0])
                || !stage.is_animating(row[0])
                || (state.config.suspend_mobject_updating && !stage.is_updating_suspended(row[0]))
        })
    {
        return false;
    }
    let mut by_start: Vec<_> = rows.iter().map(|row| (row[1], row[0])).collect();
    by_start.sort_unstable_by_key(|&(_, original)| stage.snapshot_handle(original));
    if by_start.windows(2).any(|pair| pair[0].1 == pair[1].1) {
        return false;
    }
    by_start.sort_unstable_by_key(|&(start, _)| stage.snapshot_handle(start));
    if by_start.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return false;
    }
    let original_for = |start| {
        by_start
            .binary_search_by_key(&stage.snapshot_handle(start), |&(candidate, _)| {
                stage.snapshot_handle(candidate)
            })
            .ok()
            .map(|index| by_start[index].1)
    };
    for row in rows {
        let Some(original) = stage.get(row[0]) else {
            return false;
        };
        let Some(start) = stage.get(row[1]) else {
            return false;
        };
        let declared_children = if row[0] == state.mobject() {
            let visible = original.submobjects();
            if value.one_by_one {
                if visible.len() > 1
                    || visible
                        .first()
                        .is_some_and(|member| !value.all_submobs.contains(member))
                {
                    return false;
                }
            } else if !value.all_submobs.starts_with(visible) {
                return false;
            }
            value.all_submobs.as_slice()
        } else {
            original.submobjects()
        };
        if declared_children.len() != start.submobjects().len()
            || declared_children
                .iter()
                .zip(start.submobjects())
                .any(|(&original, &start)| original_for(start) != Some(original))
        {
            return false;
        }
    }
    true
}

fn wiggle_parameters_valid(value: &WiggleOutThenIn) -> bool {
    value.scale_value.is_finite()
        && value.rotation_angle.is_finite()
        && value.n_wiggles.is_finite()
        && value
            .scale_about_point
            .is_none_or(|point| point.iter().all(|value| value.is_finite()))
        && value
            .rotate_about_point
            .is_none_or(|point| point.iter().all(|value| value.is_finite()))
}

fn flash_parameters_valid(value: &VShowPassingFlash) -> bool {
    value.time_width.is_finite() && value.time_width > 0.0 && value.taper_width.is_finite()
}

// Profiles are begin-time data, not the current (gaussian-windowed) widths.
// Bind them to the original geometry before allowing a restored carrier to
// index or publish them. This also excludes forged, duplicate or omitted rows.
fn flash_profiles_valid(stage: &Stage, value: &VShowPassingFlash) -> bool {
    let mut profiles = value.widths.iter();
    for row in value.state.families() {
        if row.len() != 2 {
            return false;
        }
        let (Some(original), Some(start)) = (stage.get(row[0]), stage.get(row[1])) else {
            return false;
        };
        let Some(start_widths) = start.buffer.read_column("stroke_width") else {
            continue;
        };
        let Some((member, profile)) = profiles.next() else {
            return false;
        };
        if *member != row[0]
            || profile.len() != start_widths.len()
            || original.buffer.len() != start.buffer.len()
            || original.buffer.schema() != start.buffer.schema()
        {
            return false;
        }
        let n = start_widths.len();
        if start_widths
            .iter()
            .zip(profile)
            .enumerate()
            .any(|(i, (&width, &saved))| {
                let x = if n > 1 {
                    i as f64 / (n as f64 - 1.0)
                } else {
                    0.0
                };
                let expected = f64::from(width) * value.taper_kernel(x);
                !saved.is_finite() || saved.to_bits() != expected.to_bits()
            })
        {
            return false;
        }
    }
    profiles.next().is_none()
}

fn border_parameters_valid(value: &DrawBorderThenFill) -> bool {
    value.stroke_width.is_finite()
        && value.stroke_width >= 0.0
        && value.stroke_width <= f64::from(f32::MAX)
        && value
            .stroke_color
            .is_none_or(|color| color.iter().all(|component| component.is_finite()))
}

// Execution parameters retain their binary64 identity, including signed zero.
// They are bit fields rather than canonicalized geometric values.
fn put_float(writer: &mut Writer, value: f64) {
    writer.put_u64(value.to_bits());
}
fn get_float(reader: &mut Reader<'_>) -> Result<f64, Error> {
    let value = f64::from_bits(reader.get_u64()?);
    if !value.is_finite() {
        return Err(Error::Invalid("non-finite native parameter"));
    }
    Ok(value)
}
fn put_vec(writer: &mut Writer, value: [f64; 3]) {
    for component in value {
        put_float(writer, component);
    }
}
fn get_vec(reader: &mut Reader<'_>) -> Result<[f64; 3], Error> {
    Ok([get_float(reader)?, get_float(reader)?, get_float(reader)?])
}
fn put_optional_vec(writer: &mut Writer, value: Option<[f64; 3]>) {
    writer.put_bool(value.is_some());
    if let Some(value) = value {
        put_vec(writer, value);
    }
}
fn get_optional_vec(reader: &mut Reader<'_>) -> Result<Option<[f64; 3]>, Error> {
    if reader.get_bool()? {
        Ok(Some(get_vec(reader)?))
    } else {
        Ok(None)
    }
}
fn put_count(writer: &mut Writer, count: usize) -> Result<(), Error> {
    if count > MAX_ITEMS {
        return Err(Error::Invalid("native collection exceeds its bound"));
    }
    writer.put_u32(u32::try_from(count).map_err(|_| Error::Invalid("native count overflow"))?);
    Ok(())
}

struct Budget {
    remaining: usize,
    native_items: usize,
}
impl Budget {
    fn native_node(&mut self, depth: usize) -> Result<(), Error> {
        if depth > MAX_NATIVE_DEPTH || self.native_items >= MAX_ITEMS {
            return Err(Error::Invalid(
                "native nesting or node count exceeds its bound",
            ));
        }
        self.native_items += 1;
        Ok(())
    }

    fn charge<T>(&mut self, count: usize) -> Result<(), Error> {
        let bytes = count
            .checked_mul(std::mem::size_of::<T>())
            .ok_or(Error::Invalid("allocation size overflow"))?;
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or(Error::Invalid("decoded native allocation budget exceeded"))?;
        Ok(())
    }
    fn vector<T>(&mut self, count: usize) -> Result<Vec<T>, Error> {
        self.charge::<T>(count)?;
        let mut out = Vec::new();
        out.try_reserve_exact(count)
            .map_err(|_| SerialError::AllocationFailed {
                needed: count.saturating_mul(std::mem::size_of::<T>()),
            })?;
        Ok(out)
    }
}

fn charge_carrier(budget: &mut Budget, kind: u8) -> Result<(), Error> {
    match kind {
        1 => budget.charge::<Transform>(1),
        2 => budget.charge::<Rotating>(1),
        3 => budget.charge::<VFade>(1),
        4 => budget.charge::<ShowPartial>(1),
        5 => budget.charge::<DrawBorderThenFill>(1),
        6 => budget.charge::<AnimationGroup>(1),
        7 => budget.charge::<ShowIncreasingSubsets>(1),
        8 => budget.charge::<WiggleOutThenIn>(1),
        9 => budget.charge::<VShowPassingFlash>(1),
        10 | 14 => budget.charge::<MoveAlongPath>(1),
        11 => budget.charge::<FadeTransform>(1),
        12 => budget.charge::<Succession>(1),
        13 => budget.charge::<TransformMatchingParts>(1),
        _ => Err(Error::Invalid("unknown native animation kind")),
    }
}

fn charge_path_table(budget: &mut Budget, points: usize) -> Result<(), Error> {
    // A path with n = 2c + 1 records builds c lengths and c + 1 cumulative
    // lengths. Account for that derived table and conservative Arc/Vec headers
    // before reconstructing the Chisel geometry.
    budget.charge::<f64>(points)?;
    budget.charge::<usize>(24)
}

fn charge_group_timing(budget: &mut Budget, children: usize) -> Result<(), Error> {
    // A cached interval has two bounded exact positions. Re-derivation and
    // semantic validation can briefly retain both tables plus duration and
    // arithmetic temporaries. Charge their worst-case integer storage before
    // resolving any timing, even when ordinary seconds need much less.
    let positions = children
        .checked_mul(6)
        .and_then(|count| count.checked_add(8))
        .ok_or(Error::Invalid("group timing allocation overflow"))?;
    budget.charge::<FramePosition>(positions)?;
    let words = positions
        .checked_mul(FramePosition::MAX_RATIO_BYTES)
        .ok_or(Error::Invalid("group timing allocation overflow"))?;
    budget.charge::<u8>(words)
}

fn charge_matching_validation(budget: &mut Budget, members: usize) -> Result<(), Error> {
    // Sorted durable-handle index, DFS state, and bounded iterative stack.
    budget.charge::<(u32, u32, usize)>(members)?;
    budget.charge::<u8>(members)?;
    budget.charge::<(usize, usize)>(members)
}

fn charge_rate(budget: &mut Budget, rate: &RateFunc) -> Result<(), Error> {
    budget.charge::<RateFunc>(1)?;
    match rate {
        RateFunc::Sampled(values) => {
            budget.charge::<f64>(values.len())?;
            budget.charge::<f64>(values.len())?;
        }
        RateFunc::Exact(values) => {
            budget.charge::<crate::rate_table::ExactRateTable>(1)?;
            budget.charge::<usize>(2)?; // Arc strong/weak counters.
            budget.charge::<(u64, f64)>(values.len())?;
            budget.charge::<(u64, f64)>(values.len())?;
        }
        RateFunc::Squish { inner, .. } | RateFunc::Scaled { inner, .. } => {
            charge_rate(budget, inner)?;
        }
        _ => {}
    }
    Ok(())
}

// Admission uses the same allocation charges as decode, including temporary
// Vec-to-Arc copies. A checkpoint must never exceed its own restore budget.
fn capture_budget(animations: &[Box<dyn Animation>]) -> Result<(), Error> {
    document_budget(animations, false)
}

fn declaration_budget(animations: &[Box<dyn Animation>]) -> Result<(), Error> {
    document_budget(animations, true)
}

fn document_budget(animations: &[Box<dyn Animation>], declaration: bool) -> Result<(), Error> {
    let mut budget = Budget {
        remaining: MAX_BYTES,
        native_items: 0,
    };
    budget.charge::<Box<dyn Animation>>(animations.len())?;
    for animation in animations {
        document_native_budget(animation.as_ref(), &mut budget, 0, declaration)?;
    }
    Ok(())
}

fn document_native_budget(
    animation: &dyn Animation,
    budget: &mut Budget,
    depth: usize,
    declaration: bool,
) -> Result<(), Error> {
    budget.native_node(depth)?;
    let kind = if declaration {
        declaration_kind(animation)
    } else {
        native_kind(animation)
    }
    .ok_or(Error::Invalid("unsupported native animation"))?;
    charge_carrier(budget, kind)?;
    let state = animation.state();
    charge_rate(budget, &state.config.rate_func)?;
    budget.charge::<u8>(state.config.name.len())?;
    budget.charge::<Vec<Mob>>(state.families().len())?;
    budget.charge::<Vec<Mob>>(state.families().len())?;
    for row in state.families() {
        budget.charge::<Mob>(row.len())?;
    }
    let any = animation as &dyn Any;
    if let Some(value) = any.downcast_ref::<DrawBorderThenFill>() {
        budget.charge::<Mob>(value.crossed.len())?;
        // Phase membership validation sorts a copy and the live family.
        budget.charge::<Mob>(value.crossed.len())?;
        budget.charge::<Mob>(state.families().len())?;
    } else if let Some(value) = any.downcast_ref::<ShowIncreasingSubsets>() {
        budget.charge::<Mob>(value.all_submobs.len())?;
        // The starting family's DFS and the sorted reverse handle map.
        budget.charge::<Mob>(state.families().len())?;
        budget.charge::<(Mob, Mob)>(state.families().len())?;
    } else if let Some(value) = any.downcast_ref::<VShowPassingFlash>() {
        budget.charge::<(Mob, Vec<f64>)>(value.widths.len())?;
        for (_, profile) in &value.widths {
            budget.charge::<f64>(profile.len())?;
            budget.charge::<f32>(profile.len())?;
        }
    } else if let Some(value) = any.downcast_ref::<MoveAlongPath>() {
        if let Some(path) = value.captured_path() {
            budget.charge::<[f64; 3]>(path.point_count())?;
            charge_path_table(budget, path.point_count())?;
        } else if value.live_path().is_none() {
            return Err(Error::Invalid("path motion has a pending failure"));
        }
    } else if let Some((_, children)) = declaration_composition(animation) {
        charge_group_timing(budget, children.len())?;
        charge_rate(budget, &state.config.rate_func)?;
        budget.charge::<u8>(state.config.name.len())?;
        budget.charge::<Box<dyn Animation>>(children.len())?;
        if let Some(matching) = any.downcast_ref::<TransformMatchingParts>() {
            for (_, layout) in matching.declaration_families() {
                if layout.len() > MAX_ITEMS {
                    return Err(Error::Invalid("matching family exceeds its bound"));
                }
                budget.charge::<MatchingFamilyRow>(layout.len())?;
                // Clone the original manifest and validate its graph with a
                // sorted durable-handle index and bounded iterative DFS.
                charge_matching_validation(budget, layout.len())?;
                for (_, descendants, _) in layout {
                    if descendants.len() > MAX_ITEMS {
                        return Err(Error::Invalid("matching child list exceeds its bound"));
                    }
                    budget.charge::<Mob>(descendants.len())?;
                    budget.charge::<(u32, u32)>(descendants.len())?;
                }
            }
        }
        for child in children {
            document_native_budget(child.as_ref(), budget, depth + 1, declaration)?;
        }
    }
    Ok(())
}

fn get_count(reader: &mut Reader<'_>, minimum_bytes: usize) -> Result<usize, Error> {
    let count =
        usize::try_from(reader.get_u32()?).map_err(|_| Error::Invalid("native count overflow"))?;
    if count > MAX_ITEMS || count > reader.remaining() / minimum_bytes.max(1) {
        return Err(Error::Invalid(
            "native count exceeds the remaining document",
        ));
    }
    Ok(count)
}

fn put_mob(writer: &mut Writer, stage: &Stage, mob: Mob) -> Result<(), Error> {
    let (slot, generation) = stage
        .snapshot_handle(mob)
        .ok_or(Error::Invalid("dead or foreign prepared handle"))?;
    writer.put_u32(slot).put_u32(generation);
    Ok(())
}
fn get_mob(reader: &mut Reader<'_>, stage: &Stage) -> Result<Mob, Error> {
    stage
        .resolve_snapshot_handle(reader.get_u32()?, reader.get_u32()?)
        .ok_or(Error::Invalid(
            "prepared handle is absent from the restored snapshot",
        ))
}

fn put_matching_family(
    writer: &mut Writer,
    stage: &Stage,
    root: Mob,
    layout: &[MatchingFamilyRow],
) -> Result<(), Error> {
    put_mob(writer, stage, root)?;
    put_count(writer, layout.len())?;
    for &(member, ref descendants, empty) in layout {
        put_mob(writer, stage, member)?;
        writer.put_bool(empty);
        put_count(writer, descendants.len())?;
        for &child in descendants {
            put_mob(writer, stage, child)?;
        }
    }
    Ok(())
}

fn get_matching_family(
    reader: &mut Reader<'_>,
    stage: &Stage,
    budget: &mut Budget,
) -> Result<(Mob, Vec<MatchingFamilyRow>), Error> {
    let root = get_mob(reader, stage)?;
    let count = get_count(reader, 13)?;
    if count == 0 {
        return Err(Error::Invalid("empty matching family manifest"));
    }
    charge_matching_validation(budget, count)?;
    let mut layout = budget.vector::<MatchingFamilyRow>(count)?;
    for _ in 0..count {
        let member = get_mob(reader, stage)?;
        let empty = reader.get_bool()?;
        let count = get_count(reader, 8)?;
        // The graph validator sorts each original child list to reject
        // duplicate edges before the canonical depth-first walk.
        budget.charge::<(u32, u32)>(count)?;
        let mut children = budget.vector::<Mob>(count)?;
        for _ in 0..count {
            children.push(get_mob(reader, stage)?);
        }
        layout.push((member, children, empty));
    }
    Ok((root, layout))
}

fn put_rate(writer: &mut Writer, rate: &RateFunc) -> Result<(), Error> {
    match rate {
        RateFunc::Catalog(value) => {
            writer.put_u8(0).put_u8(value.tag());
        }
        RateFunc::Base(function) => {
            let tag = fmn_core::rate::tag_of(*function)
                .ok_or(Error::Invalid("rate has no durable native identity"))?;
            writer.put_u8(0).put_u8(tag);
        }
        RateFunc::Sampled(values) => {
            writer.put_u8(1);
            put_count(writer, values.len())?;
            for &value in values.iter() {
                put_float(writer, value);
            }
        }
        RateFunc::Squish { inner, a, b } => {
            writer.put_u8(2);
            put_float(writer, *a);
            put_float(writer, *b);
            put_rate(writer, inner)?;
        }
        RateFunc::Scaled { inner, proportion } => {
            writer.put_u8(3);
            put_float(writer, *proportion);
            put_rate(writer, inner)?;
        }
        RateFunc::Exact(values) => {
            if values.error().is_some() {
                return Err(Error::Invalid("failed exact rate has no durable carrier"));
            }
            writer.put_u8(4);
            put_count(writer, values.len())?;
            for &(key, value) in values.samples() {
                writer.put_u64(key);
                put_float(writer, value);
            }
        }
        RateFunc::Preparing(_) => {
            return Err(Error::Invalid("rate has no supported durable carrier"));
        }
    }
    Ok(())
}

fn get_rate(reader: &mut Reader<'_>, budget: &mut Budget, depth: usize) -> Result<RateFunc, Error> {
    if depth > MAX_RATE_DEPTH {
        return Err(Error::Invalid("rate nesting exceeds its bound"));
    }
    budget.charge::<RateFunc>(1)?;
    Ok(match reader.get_u8()? {
        0 => {
            crate::rate_from_tag(reader.get_u8()?).ok_or(Error::Invalid("unknown catalog rate"))?
        }
        1 => {
            let count = get_count(reader, 8)?;
            let mut values = budget.vector::<f64>(count)?;
            budget.charge::<f64>(count)?; // Vec-to-Arc allocation may briefly coexist.
            for _ in 0..count {
                values.push(get_float(reader)?);
            }
            RateFunc::Sampled(Arc::from(values))
        }
        2 => {
            let a = get_float(reader)?;
            let b = get_float(reader)?;
            RateFunc::Squish {
                inner: Box::new(get_rate(reader, budget, depth + 1)?),
                a,
                b,
            }
        }
        3 => {
            let proportion = get_float(reader)?;
            RateFunc::Scaled {
                inner: Box::new(get_rate(reader, budget, depth + 1)?),
                proportion,
            }
        }
        4 => {
            if reader.version().1 < 5 {
                return Err(Error::Invalid("exact rates require FMPC minor 5"));
            }
            let count = get_count(reader, 16)?;
            budget.charge::<crate::rate_table::ExactRateTable>(1)?;
            budget.charge::<usize>(2)?;
            budget.charge::<(u64, f64)>(count)?; // Vec-to-Box storage may briefly coexist.
            let mut samples = budget.vector::<(u64, f64)>(count)?;
            for _ in 0..count {
                samples.push((reader.get_u64()?, get_float(reader)?));
            }
            RateFunc::Exact(Arc::new(crate::rate_table::ExactRateTable::from_samples(
                samples.into_boxed_slice(),
            )?))
        }
        _ => return Err(Error::Invalid("unknown native rate kind")),
    })
}

fn put_config(writer: &mut Writer, config: &AnimConfig) -> Result<(), Error> {
    put_float(writer, config.run_time);
    writer.put_bool(config.run_time_frames.is_some());
    if let Some(frames) = config.run_time_frames {
        writer.put_u64(frames);
    }
    writer.put_bool(config.time_span.is_some());
    if let Some((start, end)) = config.time_span {
        put_float(writer, start);
        put_float(writer, end);
    }
    put_float(writer, config.lag_ratio);
    put_rate(writer, &config.rate_func)?;
    writer.put_str(&config.name).put_bool(config.remover);
    put_float(writer, config.final_alpha_value);
    writer.put_bool(config.suspend_mobject_updating);
    Ok(())
}

fn get_config(reader: &mut Reader<'_>, budget: &mut Budget) -> Result<AnimConfig, Error> {
    let run_time = get_float(reader)?;
    let run_time_frames = if reader.get_bool()? {
        Some(reader.get_u64()?)
    } else {
        None
    };
    let time_span = if reader.get_bool()? {
        Some((get_float(reader)?, get_float(reader)?))
    } else {
        None
    };
    let lag_ratio = get_float(reader)?;
    let rate_func = get_rate(reader, budget, 0)?;
    let raw_name = reader.get_str()?;
    budget.charge::<u8>(raw_name.len())?;
    let mut name = String::new();
    name.try_reserve_exact(raw_name.len())
        .map_err(|_| SerialError::AllocationFailed {
            needed: raw_name.len(),
        })?;
    name.push_str(raw_name);
    let remover = reader.get_bool()?;
    let final_alpha_value = get_float(reader)?;
    let suspend_mobject_updating = reader.get_bool()?;
    Ok(AnimConfig {
        run_time,
        run_time_frames,
        time_span,
        lag_ratio,
        rate_func,
        name,
        remover,
        final_alpha_value,
        suspend_mobject_updating,
    })
}

fn put_state(
    writer: &mut Writer,
    stage: &Stage,
    state: &AnimState,
    prepared: bool,
) -> Result<(), Error> {
    put_mob(writer, stage, state.mobject())?;
    put_config(writer, &state.config)?;
    if prepared {
        put_mob(
            writer,
            stage,
            state
                .starting_mobject()
                .ok_or(Error::Invalid("native animation has not begun"))?,
        )?;
        writer.put_bool(state.mobject_was_updating());
        put_count(writer, state.families().len())?;
        for row in state.families() {
            for &mob in row {
                put_mob(writer, stage, mob)?;
            }
        }
    }
    Ok(())
}

fn get_state(
    reader: &mut Reader<'_>,
    stage: &Stage,
    budget: &mut Budget,
    fps: u32,
    width: usize,
    prepared: bool,
) -> Result<AnimState, Error> {
    let mob = get_mob(reader, stage)?;
    let config = get_config(reader, budget)?;
    if !prepared {
        let duration = config.duration_on_grid(fps)?;
        let mut state = AnimState::new(mob, config);
        state.frame_units = duration.is_frame_native().then(|| duration.frame_units());
        state.prepared_duration = Some(duration);
        return Ok(state);
    }
    let starting = get_mob(reader, stage)?;
    let was_updating = reader.get_bool()?;
    let count = get_count(reader, width * 8)?;
    let mut families = budget.vector::<Vec<Mob>>(count)?;
    budget.charge::<Vec<Mob>>(count)?;
    for _ in 0..count {
        let mut row = budget.vector::<Mob>(width)?;
        for _ in 0..width {
            row.push(get_mob(reader, stage)?);
        }
        families.push(row);
    }
    let duration = config.duration_on_grid(fps)?;
    let mut state = AnimState::new(mob, config);
    state.starting_mobject = Some(starting);
    state.families = Arc::from(families);
    state.mobject_was_updating = was_updating;
    // Reconstruct the exact authored duration; do not round through seconds.
    state.frame_units = duration.is_frame_native().then(|| duration.frame_units());
    state.prepared_duration = Some(duration);
    Ok(state)
}

fn put_path(writer: &mut Writer, path: PathFunc) {
    match path {
        PathFunc::Straight => {
            writer.put_u8(0);
        }
        PathFunc::Arc { angle, axis } => {
            writer.put_u8(1);
            put_float(writer, angle);
            put_vec(writer, axis);
        }
    }
}
fn get_path(reader: &mut Reader<'_>) -> Result<PathFunc, Error> {
    Ok(match reader.get_u8()? {
        0 => PathFunc::Straight,
        1 => PathFunc::Arc {
            angle: get_float(reader)?,
            axis: get_vec(reader)?,
        },
        _ => return Err(Error::Invalid("unknown native path")),
    })
}

// Prepared members never run their recipe twice. Future Succession members
// retain it verbatim so their just-in-time begin can still execute it once.
fn put_preparations(writer: &mut Writer, transform: &Transform) {
    writer.put_bool(transform.start_prep.is_some());
    if let Some(prep) = &transform.start_prep {
        writer
            .put_bool(prep.opacity_zero)
            .put_bool(prep.scale.is_some());
        if let Some(scale) = prep.scale {
            put_float(writer, scale);
        }
        put_optional_vec(writer, prep.shift);
        put_optional_vec(writer, prep.move_to);
        writer.put_bool(prep.color.is_some());
        if let Some(color) = prep.color {
            for value in color {
                writer.put_u32(value.to_bits());
            }
        }
    }
    match &transform.target_prep {
        None => {
            writer.put_u8(0);
        }
        Some(TargetPrep::Indicate { scale, color }) => {
            writer.put_u8(1);
            put_float(writer, *scale);
            for value in color {
                writer.put_u32(value.to_bits());
            }
        }
        Some(TargetPrep::ReversePoints) => {
            writer.put_u8(2);
        }
        Some(TargetPrep::FadeOut { shift, scale }) => {
            writer.put_u8(3);
            put_vec(writer, *shift);
            put_float(writer, *scale);
        }
        Some(TargetPrep::Color(color)) => {
            writer.put_u8(4);
            for value in color {
                writer.put_u32(value.to_bits());
            }
        }
        Some(TargetPrep::Scale(scale)) => {
            writer.put_u8(5);
            put_float(writer, *scale);
        }
        Some(TargetPrep::Matrix(matrix)) => {
            writer.put_u8(6);
            for &row in matrix {
                put_vec(writer, row);
            }
        }
    }
}

fn get_preparations(reader: &mut Reader<'_>, transform: &mut Transform) -> Result<(), Error> {
    fn color(reader: &mut Reader<'_>) -> Result<[f32; 3], Error> {
        let value = [
            f32::from_bits(reader.get_u32()?),
            f32::from_bits(reader.get_u32()?),
            f32::from_bits(reader.get_u32()?),
        ];
        if !value.iter().all(|component| component.is_finite()) {
            return Err(Error::Invalid("non-finite native preparation color"));
        }
        Ok(value)
    }
    transform.start_prep = if reader.get_bool()? {
        Some(crate::transform::StartPrep {
            opacity_zero: reader.get_bool()?,
            scale: if reader.get_bool()? {
                Some(get_float(reader)?)
            } else {
                None
            },
            shift: get_optional_vec(reader)?,
            move_to: get_optional_vec(reader)?,
            color: if reader.get_bool()? {
                Some(color(reader)?)
            } else {
                None
            },
        })
    } else {
        None
    };
    transform.target_prep = match reader.get_u8()? {
        0 => None,
        1 => Some(TargetPrep::Indicate {
            scale: get_float(reader)?,
            color: color(reader)?,
        }),
        2 => Some(TargetPrep::ReversePoints),
        3 => Some(TargetPrep::FadeOut {
            shift: get_vec(reader)?,
            scale: get_float(reader)?,
        }),
        4 => Some(TargetPrep::Color(color(reader)?)),
        5 => Some(TargetPrep::Scale(get_float(reader)?)),
        6 => Some(TargetPrep::Matrix([
            get_vec(reader)?,
            get_vec(reader)?,
            get_vec(reader)?,
        ])),
        _ => return Err(Error::Invalid("unknown native preparation recipe")),
    };
    Ok(())
}

fn put_native(
    writer: &mut Writer,
    stage: &Stage,
    animation: &dyn Animation,
    prepared: bool,
) -> Result<(), Error> {
    let mut remaining = MAX_ITEMS;
    put_native_node(writer, stage, animation, prepared, 0, &mut remaining)
}

fn put_native_node(
    writer: &mut Writer,
    stage: &Stage,
    animation: &dyn Animation,
    prepared: bool,
    depth: usize,
    remaining: &mut usize,
) -> Result<(), Error> {
    if depth > MAX_NATIVE_DEPTH || *remaining == 0 {
        return Err(Error::Invalid(
            "native nesting or node count exceeds its bound",
        ));
    }
    *remaining -= 1;
    let kind = if prepared {
        native_kind(animation)
    } else {
        declaration_kind(animation)
    }
    .ok_or(Error::Invalid("unsupported native animation"))?;
    writer.put_u8(kind);
    let any: &dyn Any = animation;
    if let Some((controls, children)) = declaration_composition(animation) {
        // Eager groups and matching wrappers own no starting copy or zipped
        // family table. Their prepared children carry those handles. A
        // succession can reach here only as an untouched declaration.
        put_state(writer, stage, animation.state(), false)?;
        if !group_controls_supported(controls) {
            return Err(Error::Invalid("invalid native group controls"));
        }
        put_float(writer, controls.layout_lag_ratio);
        put_float(writer, controls.duration_scale);
        put_float(writer, controls.timing_run_time);
        writer.put_bool(controls.run_time_override);
        if let Some(matching) = any.downcast_ref::<TransformMatchingParts>() {
            for (root, layout) in matching.declaration_families() {
                put_matching_family(writer, stage, root, layout)?;
            }
        }
        put_count(writer, children.len())?;
        for child in children {
            put_native_node(
                writer,
                stage,
                child.as_ref(),
                prepared,
                depth + 1,
                remaining,
            )?;
        }
        return Ok(());
    }
    put_native_leaf(writer, stage, animation, prepared)
}

fn put_native_leaf(
    writer: &mut Writer,
    stage: &Stage,
    animation: &dyn Animation,
    prepared: bool,
) -> Result<(), Error> {
    let any = animation as &dyn Any;
    put_state(writer, stage, animation.state(), prepared)?;
    if let Some(value) = native_transform(animation) {
        put_mob(writer, stage, value.target)?;
        put_path(writer, value.path);
        writer.put_bool(value.replace_in_scene);
        if prepared {
            put_mob(
                writer,
                stage,
                value
                    .target_copy
                    .ok_or(Error::Invalid("missing prepared target"))?,
            )?;
        } else {
            put_preparations(writer, value);
        }
    } else if let Some(value) = any.downcast_ref::<Rotating>() {
        put_float(writer, value.angle);
        put_vec(writer, value.axis);
        put_optional_vec(writer, value.about_point);
        put_optional_vec(writer, value.about_edge);
    } else if let Some(value) = any.downcast_ref::<VFade>() {
        writer.put_bool(value.reversed);
    } else if let Some(value) = any.downcast_ref::<ShowPartial>() {
        match value.bounds {
            RevealBounds::Creation => {
                writer.put_u8(0);
            }
            RevealBounds::PassingFlash { time_width } => {
                writer.put_u8(1);
                put_float(writer, time_width);
            }
        }
        match value.geometry {
            PartialGeometry::QuadraticPath => {
                writer.put_u8(0);
            }
            PartialGeometry::SurfaceGrid { resolution, axis } => {
                writer
                    .put_u8(1)
                    .put_u64(resolution.0 as u64)
                    .put_u64(resolution.1 as u64)
                    .put_u64(axis as u64);
            }
        }
        writer
            .put_bool(value.should_match_start)
            .put_bool(value.restore_on_teardown);
    } else if let Some(value) = any.downcast_ref::<DrawBorderThenFill>() {
        if !border_parameters_valid(value) {
            return Err(Error::Invalid("invalid border/fill stroke settings"));
        }
        put_float(writer, value.stroke_width);
        writer.put_bool(value.stroke_color.is_some());
        if let Some(color) = value.stroke_color {
            for component in color {
                writer.put_u32(component.to_bits());
            }
        }
        if prepared {
            put_mob(
                writer,
                stage,
                value
                    .outline
                    .ok_or(Error::Invalid("missing prepared outline"))?,
            )?;
            put_count(writer, value.crossed.len())?;
            for &mob in &value.crossed {
                put_mob(writer, stage, mob)?;
            }
        }
    } else if let Some(value) = any.downcast_ref::<ShowIncreasingSubsets>() {
        put_count(writer, value.all_submobs.len())?;
        for &mob in &value.all_submobs {
            put_mob(writer, stage, mob)?;
        }
        writer
            .put_u8(match value.int_round {
                IntRound::Round => 0,
                IntRound::Ceil => 1,
            })
            .put_bool(value.one_by_one);
    } else if let Some(value) = any.downcast_ref::<WiggleOutThenIn>() {
        if !wiggle_parameters_valid(value) {
            return Err(Error::Invalid("invalid wiggle parameters"));
        }
        put_float(writer, value.scale_value);
        put_float(writer, value.rotation_angle);
        put_float(writer, value.n_wiggles);
        put_optional_vec(writer, value.scale_about_point);
        put_optional_vec(writer, value.rotate_about_point);
    } else if let Some(value) = any.downcast_ref::<VShowPassingFlash>() {
        if !flash_parameters_valid(value) {
            return Err(Error::Invalid("invalid passing-flash parameters"));
        }
        put_float(writer, value.time_width);
        put_float(writer, value.taper_width);
        if prepared {
            put_count(writer, value.widths.len())?;
            for (member, profile) in &value.widths {
                put_mob(writer, stage, *member)?;
                put_count(writer, profile.len())?;
                for &width in profile {
                    put_float(writer, width);
                }
            }
        }
    } else if let Some(value) = any.downcast_ref::<MoveAlongPath>() {
        if let Some(path) = value.live_path() {
            put_mob(writer, stage, path)?;
        } else {
            let path = value
                .captured_path()
                .filter(|path| captured_path_valid(path))
                .ok_or(Error::Invalid("invalid captured path motion"))?;
            put_count(writer, path.point_count())?;
            for &point in path.world_points() {
                put_vec(writer, point);
            }
        }
    } else if let Some(value) = any.downcast_ref::<FadeTransform>() {
        let dim = u8::try_from(value.dim_to_match)
            .ok()
            .filter(|&dim| dim < 3)
            .ok_or(Error::Invalid("invalid cross-fade matching dimension"))?;
        put_mob(writer, stage, value.to_add_on_completion)?;
        writer
            .put_bool(value.stretch)
            .put_u8(dim)
            .put_bool(value.pieces);
        if prepared {
            put_mob(
                writer,
                stage,
                value
                    .ending
                    .ok_or(Error::Invalid("missing cross-fade ending"))?,
            )?;
            let saved = fade_source(stage, value)
                .and_then(|source| stage.saved_state(source))
                .ok_or(Error::Invalid("missing cross-fade saved source"))?;
            put_mob(writer, stage, saved)?;
        }
    }
    Ok(())
}

fn get_native(
    reader: &mut Reader<'_>,
    stage: &Stage,
    budget: &mut Budget,
    fps: u32,
) -> Result<Box<dyn Animation>, Error> {
    get_native_node(reader, stage, budget, fps, 0)
}

fn get_native_node(
    reader: &mut Reader<'_>,
    stage: &Stage,
    budget: &mut Budget,
    fps: u32,
    depth: usize,
) -> Result<Box<dyn Animation>, Error> {
    budget.native_node(depth)?;
    let kind = reader.get_u8()?;
    if !(1..=11).contains(&kind) && kind != 13 {
        return Err(Error::Invalid("unknown native animation kind"));
    }
    if kind >= 7 && reader.version().1 < 3 {
        return Err(Error::Invalid(
            "native animation kind requires FMPC minor 3",
        ));
    }
    if kind >= 10 && reader.version().1 < 4 {
        return Err(Error::Invalid(
            "native animation kind requires FMPC minor 4",
        ));
    }
    if kind == 13 && reader.version().1 < 6 {
        return Err(Error::Invalid("shape matching requires FMPC minor 6"));
    }
    charge_carrier(budget, kind)?;
    if matches!(kind, 6 | 13) {
        let mob = get_mob(reader, stage)?;
        let config = get_config(reader, budget)?;
        let controls = GroupContinuationControls {
            layout_lag_ratio: get_float(reader)?,
            duration_scale: get_float(reader)?,
            timing_run_time: get_float(reader)?,
            run_time_override: reader.get_bool()?,
        };
        if !group_controls_supported(controls) {
            return Err(Error::Invalid("invalid native group controls"));
        }
        let matching_families = if kind == 13 {
            Some((
                get_matching_family(reader, stage, budget)?,
                get_matching_family(reader, stage, budget)?,
            ))
        } else {
            None
        };
        let count = get_count(reader, 1)?;
        if count > MAX_ITEMS - budget.native_items {
            return Err(Error::Invalid("native node count exceeds its bound"));
        }
        charge_group_timing(budget, count)?;
        charge_rate(budget, &config.rate_func)?;
        budget.charge::<u8>(config.name.len())?;
        let mut children = budget.vector::<Box<dyn Animation>>(count)?;
        for _ in 0..count {
            children.push(get_native_node(reader, stage, budget, fps, depth + 1)?);
        }
        let group = AnimationGroup::from_continuation(
            AnimState::new(mob, config),
            children,
            controls,
            fps,
        )?;
        return Ok(if let Some((source, target)) = matching_families {
            Box::new(TransformMatchingParts::from_continuation(
                group, source, target,
            )) as Box<dyn Animation>
        } else {
            Box::new(group) as Box<dyn Animation>
        });
    }
    get_native_leaf(reader, stage, budget, fps, kind, true)
}

fn get_native_leaf(
    reader: &mut Reader<'_>,
    stage: &Stage,
    budget: &mut Budget,
    fps: u32,
    kind: u8,
    prepared: bool,
) -> Result<Box<dyn Animation>, Error> {
    if kind == 14 && reader.version().1 < 8 {
        return Err(Error::Invalid("live path motion requires FMPC minor 8"));
    }
    let width = if matches!(kind, 1 | 5 | 11) { 3 } else { 2 };
    let state = get_state(reader, stage, budget, fps, width, prepared)?;
    Ok(match kind {
        1 => {
            let target = get_mob(reader, stage)?;
            let path = get_path(reader)?;
            let replace = reader.get_bool()?;
            let mut value = Transform::new(state.mobject(), target);
            value.state = state;
            value.path = path;
            value.replace_in_scene = replace;
            if prepared {
                value.target_copy = Some(get_mob(reader, stage)?);
            } else {
                get_preparations(reader, &mut value)?;
            }
            Box::new(value)
        }
        2 => {
            let mut value = Rotating::new(state.mobject());
            value.state = state;
            value.angle = get_float(reader)?;
            value.axis = get_vec(reader)?;
            value.about_point = get_optional_vec(reader)?;
            value.about_edge = get_optional_vec(reader)?;
            Box::new(value)
        }
        3 => {
            let mut value = crate::v_fade_in(state.mobject());
            value.state = state;
            value.reversed = reader.get_bool()?;
            Box::new(value)
        }
        4 => {
            let bounds = match reader.get_u8()? {
                0 => RevealBounds::Creation,
                1 => RevealBounds::PassingFlash {
                    time_width: get_float(reader)?,
                },
                _ => return Err(Error::Invalid("unknown reveal bounds")),
            };
            let geometry = match reader.get_u8()? {
                0 => PartialGeometry::QuadraticPath,
                1 => {
                    let rows = usize::try_from(reader.get_u64()?)
                        .map_err(|_| Error::Invalid("surface dimension overflow"))?;
                    let columns = usize::try_from(reader.get_u64()?)
                        .map_err(|_| Error::Invalid("surface dimension overflow"))?;
                    let axis = usize::try_from(reader.get_u64()?)
                        .map_err(|_| Error::Invalid("surface axis overflow"))?;
                    if axis > 1
                        || rows.checked_mul(columns).is_none()
                        || (if axis == 0 { rows } else { columns }) < 2
                    {
                        return Err(Error::Invalid("invalid prepared surface reveal"));
                    }
                    PartialGeometry::SurfaceGrid {
                        resolution: (rows, columns),
                        axis,
                    }
                }
                _ => return Err(Error::Invalid("unknown reveal geometry")),
            };
            let mut value = ShowPartial::new(state.mobject(), bounds);
            value.state = state;
            value.geometry = geometry;
            value.should_match_start = reader.get_bool()?;
            value.restore_on_teardown = reader.get_bool()?;
            Box::new(value)
        }
        5 => {
            let mut value = DrawBorderThenFill::new(state.mobject());
            value.state = state;
            value.stroke_width = get_float(reader)?;
            value.stroke_color = if reader.get_bool()? {
                Some([
                    f32::from_bits(reader.get_u32()?),
                    f32::from_bits(reader.get_u32()?),
                    f32::from_bits(reader.get_u32()?),
                ])
            } else {
                None
            };
            if !border_parameters_valid(&value) {
                return Err(Error::Invalid("invalid border/fill stroke settings"));
            }
            if prepared {
                value.outline = Some(get_mob(reader, stage)?);
                let count = get_count(reader, 8)?;
                if count > value.state.families().len() {
                    return Err(Error::Invalid("border/fill phase count exceeds its family"));
                }
                value.crossed = budget.vector::<Mob>(count)?;
                budget.charge::<Mob>(count)?;
                budget.charge::<Mob>(value.state.families().len())?;
                for _ in 0..count {
                    value.crossed.push(get_mob(reader, stage)?);
                }
            }
            Box::new(value)
        }
        7 => {
            let count = get_count(reader, 8)?;
            if prepared && count > state.families().len().saturating_sub(1) {
                return Err(Error::Invalid(
                    "reveal child count exceeds its prepared family",
                ));
            }
            let mut all_submobs = budget.vector::<Mob>(count)?;
            budget.charge::<Mob>(state.families().len())?;
            budget.charge::<(Mob, Mob)>(state.families().len())?;
            for _ in 0..count {
                all_submobs.push(get_mob(reader, stage)?);
            }
            let int_round = match reader.get_u8()? {
                0 => IntRound::Round,
                1 => IntRound::Ceil,
                _ => return Err(Error::Invalid("unknown reveal rounding rule")),
            };
            Box::new(ShowIncreasingSubsets {
                state,
                all_submobs,
                int_round,
                one_by_one: reader.get_bool()?,
                error: None,
            })
        }
        8 => {
            let mut value = WiggleOutThenIn::new(state.mobject());
            value.state = state;
            value.scale_value = get_float(reader)?;
            value.rotation_angle = get_float(reader)?;
            value.n_wiggles = get_float(reader)?;
            value.scale_about_point = get_optional_vec(reader)?;
            value.rotate_about_point = get_optional_vec(reader)?;
            Box::new(value)
        }
        9 => {
            let mut value = VShowPassingFlash::new(state.mobject());
            value.state = state;
            value.time_width = get_float(reader)?;
            value.taper_width = get_float(reader)?;
            if !flash_parameters_valid(&value) {
                return Err(Error::Invalid("invalid passing-flash parameters"));
            }
            let count = if prepared { get_count(reader, 12)? } else { 0 };
            if count > value.state.families().len() {
                return Err(Error::Invalid(
                    "flash profile count exceeds its prepared family",
                ));
            }
            value.widths = budget.vector::<(Mob, Vec<f64>)>(count)?;
            for _ in 0..count {
                let member = get_mob(reader, stage)?;
                let count = get_count(reader, 8)?;
                let mut profile = budget.vector::<f64>(count)?;
                budget.charge::<f32>(count)?;
                for _ in 0..count {
                    profile.push(get_float(reader)?);
                }
                value.widths.push((member, profile));
            }
            Box::new(value)
        }
        10 => {
            let count = get_count(reader, 24)?;
            if count == 0 || count % 2 == 0 {
                return Err(Error::Invalid("invalid captured path point count"));
            }
            charge_path_table(budget, count)?;
            let mut points = budget.vector::<[f64; 3]>(count)?;
            for _ in 0..count {
                points.push(get_vec(reader)?);
            }
            let path = PathObservation::from_world_points(points)
                .map_err(|_| Error::Invalid("invalid captured path geometry"))?;
            if !captured_path_valid(&path) {
                return Err(Error::Invalid("invalid captured path arc length"));
            }
            let mut value = MoveAlongPath::from_observation(state.mobject(), path);
            *value.state_mut() = state;
            Box::new(value)
        }
        11 => {
            let target = get_mob(reader, stage)?;
            let stretch = reader.get_bool()?;
            let dim_to_match = usize::from(reader.get_u8()?);
            if dim_to_match >= 3 {
                return Err(Error::Invalid("invalid cross-fade matching dimension"));
            }
            let pieces = reader.get_bool()?;
            let ending = if prepared {
                Some(get_mob(reader, stage)?)
            } else {
                None
            };
            let saved = if prepared {
                Some(get_mob(reader, stage)?)
            } else {
                None
            };
            let value = FadeTransform {
                state,
                ending,
                to_add_on_completion: target,
                stretch,
                dim_to_match,
                pieces,
                interpolation_scratch: Default::default(),
            };
            if prepared
                && fade_source(stage, &value).and_then(|source| stage.saved_state(source)) != saved
            {
                return Err(Error::Invalid("cross-fade saved source differs"));
            }
            Box::new(value)
        }
        14 => {
            let path = get_mob(reader, stage)?;
            let mut value = MoveAlongPath::new(state.mobject(), path);
            *value.state_mut() = state;
            Box::new(value)
        }
        _ => return Err(Error::Invalid("unknown native animation kind")),
    })
}

fn put_phase(writer: &mut Writer, phase: ContinuationPhase) {
    writer.put_u8(match phase {
        ContinuationPhase::Fresh => 0,
        ContinuationPhase::Prepared => 1,
        ContinuationPhase::Finished => 2,
    });
}

fn get_phase(reader: &mut Reader<'_>) -> Result<ContinuationPhase, Error> {
    match reader.get_u8()? {
        0 => Ok(ContinuationPhase::Fresh),
        1 => Ok(ContinuationPhase::Prepared),
        2 => Ok(ContinuationPhase::Finished),
        _ => Err(Error::Invalid("unknown native lifecycle phase")),
    }
}

fn put_position(writer: &mut Writer, position: &FramePosition) -> Result<(), Error> {
    let (negative, numerator, denominator) = position.exact_parts();
    writer.put_bool(negative);
    for (exponent, words) in [numerator, denominator] {
        writer.put_i32(exponent);
        put_count(writer, words.len())?;
        for &word in words {
            writer.put_u64(word);
        }
    }
    Ok(())
}

fn get_position(reader: &mut Reader<'_>, budget: &mut Budget) -> Result<FramePosition, Error> {
    let negative = reader.get_bool()?;
    let mut component = || -> Result<(i32, Vec<u64>), Error> {
        let exponent = reader.get_i32()?;
        let count = get_count(reader, 8)?;
        if count > FramePosition::MAX_RATIO_BYTES / 16 {
            return Err(Error::Invalid("exact playback position exceeds its bound"));
        }
        budget.charge::<u64>(count.saturating_mul(3))?;
        let mut words = budget.vector::<u64>(count)?;
        for _ in 0..count {
            words.push(reader.get_u64()?);
        }
        Ok((exponent, words))
    };
    let numerator = component()?;
    let denominator = component()?;
    FramePosition::from_exact_parts(negative, numerator, denominator)
        .map_err(AnimError::Clock)
        .map_err(Error::Animation)
}

fn member_phase(member: Option<&MemberPlayback>) -> ContinuationPhase {
    match member {
        None => ContinuationPhase::Fresh,
        Some(member) if member.finished => ContinuationPhase::Finished,
        Some(_) => ContinuationPhase::Prepared,
    }
}

fn put_checkpoint(writer: &mut Writer, checkpoint: Option<&MemberCheckpoint>) -> Result<(), Error> {
    writer.put_bool(checkpoint.is_some());
    if let Some(checkpoint) = checkpoint {
        writer.put_bytes(&checkpoint.primary.to_bytes_with_limits(limits(MAX_BYTES))?);
        put_count(writer, checkpoint.detached.len())?;
        for detached in &checkpoint.detached {
            writer.put_bytes(&detached.to_bytes_with_limits(limits(MAX_BYTES))?);
        }
    }
    Ok(())
}

fn get_checkpoint(
    reader: &mut Reader<'_>,
    stage: &Stage,
    budget: &mut Budget,
) -> Result<Option<MemberCheckpoint>, Error> {
    if reader.get_bool()? {
        let primary = FamilyCheckpoint::from_bytes_with_budget(
            reader.get_bytes()?,
            stage,
            &mut budget.remaining,
        )?;
        let count = get_count(reader, 4)?;
        let mut detached = budget.vector::<FamilyCheckpoint>(count)?;
        for _ in 0..count {
            detached.push(FamilyCheckpoint::from_bytes_with_budget(
                reader.get_bytes()?,
                stage,
                &mut budget.remaining,
            )?);
        }
        Ok(Some(MemberCheckpoint { primary, detached }))
    } else {
        Ok(None)
    }
}

fn put_closed_node(
    writer: &mut Writer,
    stage: &Stage,
    animation: &dyn Animation,
    phase: ContinuationPhase,
    depth: usize,
    remaining: &mut usize,
) -> Result<(), Error> {
    if depth > MAX_NATIVE_DEPTH || *remaining == 0 {
        return Err(Error::Invalid(
            "native nesting or node count exceeds its bound",
        ));
    }
    *remaining -= 1;
    let kind = declaration_kind(animation).ok_or(Error::Invalid("unsupported native animation"))?;
    writer.put_u8(kind);
    put_phase(writer, phase);
    let Some((controls, children)) = declaration_composition(animation) else {
        return put_native_leaf(writer, stage, animation, phase != ContinuationPhase::Fresh);
    };
    put_state(writer, stage, animation.state(), false)?;
    put_float(writer, controls.layout_lag_ratio);
    put_float(writer, controls.duration_scale);
    put_float(writer, controls.timing_run_time);
    writer.put_bool(controls.run_time_override);
    let any = animation as &dyn Any;
    if let Some(matching) = any.downcast_ref::<TransformMatchingParts>() {
        for (root, layout) in matching.declaration_families() {
            put_matching_family(writer, stage, root, layout)?;
        }
    }
    put_count(writer, children.len())?;
    let succession = any.downcast_ref::<Succession>();
    if let Some(value) = succession {
        put_count(writer, value.active)?;
        writer.put_bool(value.replayable).put_bool(value.replaying);
        writer.put_bool(value.last_time.is_some());
        if let Some(time) = value.last_time {
            put_float(writer, time);
        }
        writer.put_bool(value.last_exact_position.is_some());
        if let Some(position) = &value.last_exact_position {
            put_position(writer, position)?;
        }
        put_count(writer, value.playback.len())?;
        for member in &value.playback {
            writer.put_bool(member.finished);
            put_checkpoint(writer, member.before.as_ref())?;
            put_checkpoint(writer, member.prepared.as_ref())?;
            put_checkpoint(writer, member.completed.as_ref())?;
        }
    }
    for (index, child) in children.iter().enumerate() {
        let child_phase = succession.map_or(phase, |value| member_phase(value.playback.get(index)));
        put_closed_node(
            writer,
            stage,
            child.as_ref(),
            child_phase,
            depth + 1,
            remaining,
        )?;
    }
    Ok(())
}

fn get_closed_node(
    reader: &mut Reader<'_>,
    stage: &Stage,
    budget: &mut Budget,
    fps: u32,
    depth: usize,
    expected_phase: ContinuationPhase,
) -> Result<Box<dyn Animation>, Error> {
    budget.native_node(depth)?;
    let kind = reader.get_u8()?;
    if !(1..=14).contains(&kind) {
        return Err(Error::Invalid("unknown native animation kind"));
    }
    let phase = get_phase(reader)?;
    if phase != expected_phase {
        return Err(Error::Invalid(
            "native child lifecycle disagrees with its owner",
        ));
    }
    charge_carrier(budget, kind)?;
    if !matches!(kind, 6 | 12 | 13) {
        return get_native_leaf(
            reader,
            stage,
            budget,
            fps,
            kind,
            phase != ContinuationPhase::Fresh,
        );
    }
    let mob = get_mob(reader, stage)?;
    let config = get_config(reader, budget)?;
    let controls = GroupContinuationControls {
        layout_lag_ratio: get_float(reader)?,
        duration_scale: get_float(reader)?,
        timing_run_time: get_float(reader)?,
        run_time_override: reader.get_bool()?,
    };
    if !group_controls_supported(controls) {
        return Err(Error::Invalid("invalid native composition controls"));
    }
    let matching_families = if kind == 13 {
        Some((
            get_matching_family(reader, stage, budget)?,
            get_matching_family(reader, stage, budget)?,
        ))
    } else {
        None
    };
    let count = get_count(reader, 2)?;
    if count > MAX_ITEMS - budget.native_items {
        return Err(Error::Invalid("native node count exceeds its bound"));
    }
    charge_group_timing(budget, count)?;
    charge_rate(budget, &config.rate_func)?;
    budget.charge::<u8>(config.name.len())?;
    let succession = if kind == 12 {
        let active = get_count(reader, 0)?;
        let replayable = reader.get_bool()?;
        let replaying = reader.get_bool()?;
        let last_time = if reader.get_bool()? {
            // A huge internal exact position can project to infinity even
            // when a parent compresses it into a short, valid frame segment.
            // The lifecycle validator binds this projection to the exact
            // position; cursors without an exact position still need finite
            // seconds. Never reconstruct the rational cursor from this hint.
            Some(f64::from_bits(reader.get_u64()?))
        } else {
            None
        };
        let last_exact_position = if reader.get_bool()? {
            Some(get_position(reader, budget)?)
        } else {
            None
        };
        let initialized = get_count(reader, 4)?;
        if initialized > count || active >= count {
            return Err(Error::Invalid("succession cursor exceeds its member table"));
        }
        let mut playback = budget.vector::<MemberPlayback>(initialized)?;
        for _ in 0..initialized {
            playback.push(MemberPlayback {
                finished: reader.get_bool()?,
                before: get_checkpoint(reader, stage, budget)?,
                prepared: get_checkpoint(reader, stage, budget)?,
                completed: get_checkpoint(reader, stage, budget)?,
            });
        }
        Some(SuccessionContinuation {
            active,
            playback,
            replayable,
            replaying,
            last_time,
            last_exact_position,
        })
    } else {
        None
    };
    let mut children = budget.vector::<Box<dyn Animation>>(count)?;
    for index in 0..count {
        let child_phase = succession
            .as_ref()
            .map_or(phase, |value| member_phase(value.playback.get(index)));
        children.push(get_closed_node(
            reader,
            stage,
            budget,
            fps,
            depth + 1,
            child_phase,
        )?);
    }
    let state = AnimState::new(mob, config);
    if let Some(playback) = succession {
        return Ok(Box::new(Succession::from_closed_continuation(
            state, children, controls, fps, phase, playback,
        )?));
    }
    let group = AnimationGroup::from_closed_continuation(state, children, controls, fps, phase)?;
    Ok(if let Some((source, target)) = matching_families {
        Box::new(TransformMatchingParts::from_closed_continuation(
            group,
            source,
            target,
            phase != ContinuationPhase::Fresh,
            phase == ContinuationPhase::Finished,
        )) as Box<dyn Animation>
    } else {
        Box::new(group) as Box<dyn Animation>
    })
}

fn closed_structure_valid(animation: &dyn Animation, phase: ContinuationPhase, fps: u32) -> bool {
    let state = animation.state();
    if !config_supported(&state.config) || animation.deferred_error().is_some() {
        return false;
    }
    let any = animation as &dyn Any;
    if let Some(value) = any.downcast_ref::<Succession>() {
        return value.closed_lifecycle_valid(phase, fps)
            && value.animations().iter().enumerate().all(|(index, child)| {
                closed_structure_valid(child.as_ref(), member_phase(value.playback.get(index)), fps)
            });
    }
    if let Some(group) = native_group(animation) {
        if let Some(matching) = any.downcast_ref::<TransformMatchingParts>()
            && !matching.closed_lifecycle_valid(
                phase != ContinuationPhase::Fresh,
                phase == ContinuationPhase::Finished,
            )
        {
            return false;
        }
        return group.closed_lifecycle_valid(phase)
            && group.closed_timing_valid(fps, phase)
            && group
                .animations()
                .iter()
                .all(|child| closed_structure_valid(child.as_ref(), phase, fps));
    }
    let Ok(duration) = state.config.duration_on_grid(fps) else {
        return false;
    };
    if state.prepared_duration() != Some(&duration)
        || state.frame_units().map(f64::to_bits)
            != duration
                .is_frame_native()
                .then(|| duration.frame_units().to_bits())
    {
        return false;
    }
    if phase != ContinuationPhase::Fresh {
        return state.starting_mobject().is_some();
    }
    state.starting_mobject().is_none()
        && state.families().is_empty()
        && !state.mobject_was_updating()
        && native_transform(animation).is_none_or(|value| value.target_copy.is_none())
        && any
            .downcast_ref::<DrawBorderThenFill>()
            .is_none_or(|value| value.outline.is_none() && value.crossed.is_empty())
        && any
            .downcast_ref::<VShowPassingFlash>()
            .is_none_or(|value| value.widths.is_empty())
        && any
            .downcast_ref::<FadeTransform>()
            .is_none_or(|value| value.ending.is_none())
}

/// Supplemental content belongs only to native reveal members whose prepared
/// manifests retain the original identities after detaching them. Binding each
/// saved descendant prevents a forged extra family from rewriting an unrelated
/// object when a resumed succession later rewinds.
fn validate_checkpoint_ownership(
    stage: &Stage,
    animation: &dyn Animation,
    budget: &mut Budget,
) -> Result<bool, Error> {
    fn visit_subsets(animation: &dyn Animation, visit: &mut impl FnMut(&ShowIncreasingSubsets)) {
        let any = animation as &dyn Any;
        if let Some(subsets) = any.downcast_ref::<ShowIncreasingSubsets>() {
            if subsets.state.starting_mobject().is_some() {
                visit(subsets);
            }
        } else if let Some((_, children)) = declaration_composition(animation) {
            for child in children {
                visit_subsets(child.as_ref(), visit);
            }
        }
    }

    if let Some(succession) = (animation as &dyn Any).downcast_ref::<Succession>() {
        for (child, member) in succession.animations().iter().zip(&succession.playback) {
            let checkpoints = [
                member.before.as_ref(),
                member.prepared.as_ref(),
                member.completed.as_ref(),
            ];
            let direct_subset = (child.as_ref() as &dyn Any).is::<ShowIncreasingSubsets>();
            if direct_subset
                || checkpoints
                    .iter()
                    .flatten()
                    .any(|saved| !saved.detached.is_empty())
            {
                let mut owned_count = 0usize;
                let mut root_count = 0usize;
                visit_subsets(child.as_ref(), &mut |subsets| {
                    owned_count = owned_count.saturating_add(subsets.state.families().len());
                    root_count = root_count.saturating_add(subsets.all_submobs.len());
                });
                let mut owned = budget.vector::<Mob>(owned_count)?;
                let mut roots = budget.vector::<Mob>(root_count)?;
                visit_subsets(child.as_ref(), &mut |subsets| {
                    owned.extend(subsets.state.families().iter().map(|row| row[0]));
                    roots.extend_from_slice(&subsets.all_submobs);
                });
                owned.sort_unstable_by_key(|&mob| stage.snapshot_handle(mob));
                owned.dedup();
                roots.sort_unstable_by_key(|&mob| stage.snapshot_handle(mob));
                roots.dedup();
                let index_of = |members: &[Mob], member| {
                    members.binary_search_by_key(&stage.snapshot_handle(member), |&mob| {
                        stage.snapshot_handle(mob)
                    })
                };
                for saved in checkpoints.into_iter().flatten() {
                    let mut primary = budget.vector::<Mob>(saved.primary.members().len())?;
                    primary.extend(saved.primary.members());
                    primary.sort_unstable_by_key(|&mob| stage.snapshot_handle(mob));
                    let mut detached_roots = budget.vector::<Mob>(saved.detached.len())?;
                    let mut covered = budget.vector::<bool>(owned.len())?;
                    covered.resize(owned.len(), false);
                    for member in &primary {
                        if let Ok(index) = index_of(&owned, *member) {
                            covered[index] = true;
                        }
                    }
                    for detached in &saved.detached {
                        let root = detached.root();
                        if index_of(&roots, root).is_err() || index_of(&primary, root).is_ok() {
                            return Ok(false);
                        }
                        detached_roots.push(root);
                        for member in detached.members() {
                            let Ok(index) = index_of(&owned, member) else {
                                return Ok(false);
                            };
                            covered[index] = true;
                        }
                    }
                    detached_roots.sort_unstable_by_key(|&mob| stage.snapshot_handle(mob));
                    if detached_roots.windows(2).any(|pair| pair[0] == pair[1])
                        || (direct_subset && covered.contains(&false))
                    {
                        return Ok(false);
                    }
                }
            }
        }
    }
    if let Some((_, children)) = declaration_composition(animation) {
        for child in children {
            if !validate_checkpoint_ownership(stage, child.as_ref(), budget)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

struct ClosedValidation<'a> {
    initial: Snapshot,
    stage: Stage,
    ancestors: Vec<(&'a Succession, usize)>,
    fps: u32,
}

impl ClosedValidation<'_> {
    fn reset(&mut self) -> Result<(), Error> {
        self.stage.restore(&self.initial);
        for &(succession, target) in &self.ancestors {
            for member in succession.playback.iter().rev() {
                member
                    .before
                    .as_ref()
                    .ok_or(Error::Invalid("missing member before checkpoint"))?
                    .restore(&mut self.stage)?;
            }
            for member in succession.playback.iter().take(target) {
                member
                    .completed
                    .as_ref()
                    .ok_or(Error::Invalid("missing member completed checkpoint"))?
                    .restore(&mut self.stage)?;
            }
            succession.playback[target]
                .prepared
                .as_ref()
                .ok_or(Error::Invalid("missing member prepared checkpoint"))?
                .restore(&mut self.stage)?;
        }
        Ok(())
    }
}

fn validate_closed_node<'a>(
    context: &mut ClosedValidation<'a>,
    animation: &'a dyn Animation,
    phase: ContinuationPhase,
) -> Result<bool, Error> {
    let any = animation as &dyn Any;
    if let Some(succession) = any.downcast_ref::<Succession>() {
        for (index, child) in succession.animations().iter().enumerate() {
            let member = succession.playback.get(index);
            if member.is_some() {
                context.ancestors.push((succession, index));
            }
            if !validate_closed_node(context, child.as_ref(), member_phase(member))? {
                return Ok(false);
            }
            if let Some(member) = member {
                if let Some(completed) = &member.completed {
                    context.reset()?;
                    completed.restore(&mut context.stage)?;
                    if context.stage.is_animating(completed.root()) {
                        return Ok(false);
                    }
                }
                context.ancestors.pop();
            }
        }
        return Ok(true);
    }
    if let Some(group) = native_group(animation) {
        if let Some(matching) = any.downcast_ref::<TransformMatchingParts>()
            && !matching.declaration_families_valid(&context.stage)
        {
            return Ok(false);
        }
        for child in group.animations() {
            if !validate_closed_node(context, child.as_ref(), phase)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    context.reset()?;
    if phase == ContinuationPhase::Fresh {
        // Geometry can still be changed by an earlier member. Check the
        // immutable recipe/handles, without pretending that future begin has
        // happened in today's intermediate family layout.
        crate::animation::validate_begin_state(
            animation.state(),
            &context.stage,
            animation.preflight_mobjects(),
        )?;
        return Ok(true);
    }
    if !prepared_valid(&context.stage, animation, context.fps)? {
        return Ok(false);
    }
    // A leaf's output may be reused by a later Succession member, but may
    // never alias one of its own immutable prepared interpolation endpoints.
    let mut outputs: Vec<_> = animation
        .state()
        .families()
        .iter()
        .map(|row| row[0])
        .collect();
    outputs.sort_unstable_by_key(|&mob| context.stage.snapshot_handle(mob));
    if outputs.windows(2).any(|pair| pair[0] == pair[1]) {
        return Ok(false);
    }
    for row in animation.state().families() {
        if row[1..].iter().any(|&endpoint| {
            outputs
                .binary_search_by_key(&context.stage.snapshot_handle(endpoint), |&mob| {
                    context.stage.snapshot_handle(mob)
                })
                .is_ok()
        }) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn validate_closed_play(
    stage: &Stage,
    animations: &[Box<dyn Animation>],
    fps: u32,
    budget: &mut Budget,
) -> Result<bool, Error> {
    if !animations.iter().all(|animation| {
        stage.is_animating(animation.state().mobject())
            && closed_structure_valid(animation.as_ref(), ContinuationPhase::Prepared, fps)
    }) {
        return Ok(false);
    }
    for animation in animations {
        if !validate_checkpoint_ownership(stage, animation.as_ref(), budget)? {
            return Ok(false);
        }
    }
    let ancestors = budget.vector::<(&Succession, usize)>(MAX_NATIVE_DEPTH + 1)?;
    let (initial, isolated) = stage.continuation_validation_context(&mut budget.remaining)?;
    let mut context = ClosedValidation {
        initial,
        stage: isolated,
        ancestors,
        fps,
    };
    for animation in animations {
        if !validate_closed_node(
            &mut context,
            animation.as_ref(),
            ContinuationPhase::Prepared,
        )? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn prepared_group_valid(stage: &Stage, group: &AnimationGroup, fps: u32) -> Result<bool, Error> {
    if !group.continuation_lifecycle_valid(stage) {
        return Ok(false);
    }
    for child in group.animations() {
        if !prepared_valid(stage, child.as_ref(), fps)? {
            return Ok(false);
        }
    }
    if !group.continuation_timing_valid(fps) {
        return Ok(false);
    }
    // Children have each passed their prepared-state validation above.
    // Repeating the group's recursive pre-begin validation would wrongly
    // require a matching child's original family shape after alignment.
    crate::animation::validate_begin_state(group.state(), stage, [group.state().mobject()])?;
    Ok(true)
}

fn prepared_valid(stage: &Stage, animation: &dyn Animation, fps: u32) -> Result<bool, Error> {
    if native_kind(animation).is_none() || !config_supported(&animation.state().config) {
        return Ok(false);
    }
    let any = animation as &dyn Any;
    if let Some(matching) = any.downcast_ref::<TransformMatchingParts>() {
        if !matching.continuation_lifecycle_valid(stage)
            || !matching.declaration_families_valid(stage)
        {
            return Ok(false);
        }
        return prepared_group_valid(stage, matching.declaration_group(), fps);
    }
    if let Some(group) = any.downcast_ref::<AnimationGroup>() {
        return prepared_group_valid(stage, group, fps);
    }
    if !native_parameters_valid(stage, animation) {
        return Ok(false);
    }
    animation.validate_begin(stage)?;
    let state = animation.state();
    let Some(starting) = state.starting_mobject() else {
        return Ok(false);
    };
    if !stage.contains(starting)
        || !stage.is_animating(state.mobject())
        || (state.mobject_was_updating() && !state.config.suspend_mobject_updating)
        || (state.config.suspend_mobject_updating && !stage.is_updating_suspended(state.mobject()))
    {
        return Ok(false);
    }
    let duration = state.config.duration_on_grid(fps)?;
    if state.prepared_duration() != Some(&duration)
        || state.frame_units() != duration.is_frame_native().then(|| duration.frame_units())
    {
        return Ok(false);
    }
    if (animation as &dyn Any).is::<ShowIncreasingSubsets>() {
        // Its changing root family was checked against the complete starting
        // graph above. Comparing with today's visible family would discard
        // the hidden members that finish/abort still have to release.
        return Ok(true);
    }
    let family_roots = animation.all_mobjects();
    let width = if matches!(native_kind(animation), Some(1 | 5 | 11)) {
        3
    } else {
        2
    };
    if family_roots.len() != width {
        return Ok(false);
    }
    let families: Vec<_> = family_roots.iter().map(|&mob| stage.family(mob)).collect();
    let count = families.iter().map(Vec::len).min().unwrap_or(0);
    Ok(state.families().len() == count
        && state.families().iter().enumerate().all(|(index, row)| {
            row.len() == width
                && row
                    .iter()
                    .zip(&families)
                    .all(|(&mob, family)| mob == family[index])
        }))
}

/// Serialize a completed-frame boundary of a prepared native play.
/// Unknown dynamic animation types/rates, current effects, aliases or live
/// views return None without mutating the scene. The enclosing SceneState
/// must retain the prepared starting/target entries and locked data columns.
///
/// # Errors
/// A partial frame, mismatched clock, invalid native state or exceeded budget.
pub fn capture(
    stage: &Stage,
    clock: &RationalFrameClock,
    animations: &[Box<dyn Animation>],
    open: &OpenSegment,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, Error> {
    if !open.is_at_frame_boundary() {
        return Err(Error::Invalid("finish the pending frame first"));
    }
    let mut remaining = MAX_ITEMS;
    if animations
        .iter()
        .all(|animation| closed_tree_supported(animation.as_ref(), 0, &mut remaining))
        && animations
            .iter()
            .any(|animation| requires_closed_lifecycle(animation.as_ref()))
    {
        return capture_closed(stage, clock, animations, open, max_bytes);
    }
    if animations.is_empty()
        || !open.report().purity.is_pure()
        || !native_play_supported(animations)
        || capture_budget(animations).is_err()
        || !crate::classify_play(stage, animations).is_pure()
        || crate::pure_frame::freeze_animations(stage, animations).is_err()
    {
        return Ok(None);
    }
    for animation in animations {
        if !prepared_valid(stage, animation.as_ref(), clock.fps())? {
            return Ok(None);
        }
    }
    let grid_clock = RationalFrameClock::new(clock.fps()).map_err(AnimError::Clock)?;
    let duration = crate::frame::play_duration(animations, clock.fps())?;
    let grid = grid_clock
        .segment_duration(&duration)
        .map_err(AnimError::Clock)?;
    if grid != open.segment() {
        return Ok(None);
    }
    OpenSegment::resume_closed(
        clock,
        grid,
        open.report().base_frame,
        open.stepped(),
        crate::purity::Purity::Pure,
    )?;
    let mut writer = Writer::with_limits(emission_schema(SCHEMA, animations), limits(max_bytes));
    writer
        .put_u32(clock.fps())
        .put_i64(open.report().base_frame)
        .put_i64(open.stepped());
    put_count(&mut writer, animations.len())?;
    for animation in animations {
        put_native(&mut writer, stage, animation.as_ref(), true)?;
    }
    Ok(Some(writer.finish()?))
}

fn capture_closed(
    stage: &Stage,
    clock: &RationalFrameClock,
    animations: &[Box<dyn Animation>],
    open: &OpenSegment,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, Error> {
    if !closed_effects_supported(&open.report().purity)
        || document_budget(animations, true).is_err()
        || !animations.iter().all(|animation| {
            closed_structure_valid(animation.as_ref(), ContinuationPhase::Prepared, clock.fps())
        })
    {
        return Ok(None);
    }
    let purity = crate::classify_play(stage, animations);
    if !closed_effects_supported(&purity) {
        return Ok(None);
    }
    let grid_clock = RationalFrameClock::new(clock.fps()).map_err(AnimError::Clock)?;
    let duration = crate::frame::play_duration(animations, clock.fps())?;
    let grid = grid_clock
        .segment_duration(&duration)
        .map_err(AnimError::Clock)?;
    if grid != open.segment() {
        return Ok(None);
    }
    OpenSegment::resume_closed(
        clock,
        grid,
        open.report().base_frame,
        open.stepped(),
        purity,
    )?;
    let schema = Schema {
        minor: emission_schema(SCHEMA, animations).minor.max(7),
        ..SCHEMA
    };
    let mut writer = Writer::with_limits(schema, limits(max_bytes));
    writer
        .put_u32(clock.fps())
        .put_i64(open.report().base_frame)
        .put_i64(open.stepped());
    put_count(&mut writer, animations.len())?;
    let mut remaining = MAX_ITEMS;
    for animation in animations {
        put_closed_node(
            &mut writer,
            stage,
            animation.as_ref(),
            ContinuationPhase::Prepared,
            0,
            &mut remaining,
        )?;
    }
    let bytes = writer.finish()?;
    // Admission consumes the exact same aggregate decoded-history and
    // validation-context budget as restore. No accepted checkpoint can evade
    // its own decoder by handing each member an independent allocation cap.
    match restore(stage, clock, &bytes) {
        Ok(_) => Ok(Some(bytes)),
        Err(Error::Serial(error)) => Err(Error::Serial(error)),
        Err(_) => Ok(None),
    }
}

/// Decode prepared native carriers against an already restored matching Stage.
/// No stage writes, factory work, begin/finish calls or zero-dt passes occur.
///
/// # Errors
/// Invalid framing, budget, generation, native carrier, purity or frame cursor.
pub fn restore(
    stage: &Stage,
    clock: &RationalFrameClock,
    bytes: &[u8],
) -> Result<(Vec<Box<dyn Animation>>, OpenSegment), Error> {
    let mut reader = Reader::open(bytes, SCHEMA, limits(MAX_BYTES), UnknownPolicy::Strict)?;
    let fps = reader.get_u32()?;
    if fps != clock.fps() {
        return Err(Error::Invalid("restored frame rate differs"));
    }
    let base_frame = reader.get_i64()?;
    let stepped = reader.get_i64()?;
    let count = get_count(&mut reader, 1)?;
    if count == 0 {
        return Err(Error::Invalid("empty prepared play"));
    }
    let mut budget = Budget {
        remaining: MAX_BYTES,
        native_items: 0,
    };
    let mut animations = budget.vector::<Box<dyn Animation>>(count)?;
    let closed = reader.version().1 >= 7;
    for _ in 0..count {
        animations.push(if closed {
            get_closed_node(
                &mut reader,
                stage,
                &mut budget,
                fps,
                0,
                ContinuationPhase::Prepared,
            )?
        } else {
            get_native(&mut reader, stage, &mut budget, fps)?
        });
    }
    reader.finish()?;
    let purity = crate::classify_play(stage, &animations);
    if closed {
        if !closed_effects_supported(&purity)
            || !animations
                .iter()
                .any(|animation| requires_closed_lifecycle(animation.as_ref()))
            || !validate_closed_play(stage, &animations, fps, &mut budget)?
        {
            return Err(Error::Invalid(
                "closed native lifecycle, effects or history are inconsistent",
            ));
        }
    } else {
        for animation in &animations {
            if !prepared_valid(stage, animation.as_ref(), fps)? {
                return Err(Error::Invalid(
                    "prepared families or timing are inconsistent",
                ));
            }
        }
        if !purity.is_pure() || crate::pure_frame::freeze_animations(stage, &animations).is_err() {
            return Err(Error::Invalid(
                "prepared play has effects, aliases or live views",
            ));
        }
    }
    let grid_clock = RationalFrameClock::new(fps).map_err(AnimError::Clock)?;
    let duration = crate::frame::play_duration(&animations, fps)?;
    let grid = grid_clock
        .segment_duration(&duration)
        .map_err(AnimError::Clock)?;
    let open = OpenSegment::resume_closed(clock, grid, base_frame, stepped, purity)?;
    Ok((animations, open))
}

/// Bind a fresh factory's supported native declarations, including preparation
/// recipes and effective timing overrides. This clones only known native data;
/// it never invokes arbitrary trait hooks, rate functions, preparation or begin.
///
/// # Errors
/// A dead/foreign declared handle or bounded document encoding failure.
pub fn declaration_bytes(
    stage: &Stage,
    animations: &[Box<dyn Animation>],
    overrides: DeclarationOverrides<'_>,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, Error> {
    if animations.is_empty()
        || (overrides.run_time.is_some() && overrides.run_time_frames.is_some())
        || overrides
            .rate_func
            .is_some_and(|rate| !rate_supported(rate, 0))
        || !declaration_play_supported(animations)
        || declaration_budget(animations).is_err()
    {
        return Ok(None);
    }
    if !animations
        .iter()
        .all(|animation| declaration_stage_valid(stage, animation.as_ref()))
    {
        return Ok(None);
    }
    // Overrides can introduce a new rate carrier or repeat a shared table
    // across several roots. Admit the effective tree before selecting its
    // version or writing bytes, with the same repeated charges as decode.
    let mut declared = Vec::new();
    declared
        .try_reserve_exact(animations.len())
        .map_err(|_| SerialError::AllocationFailed {
            needed: animations
                .len()
                .saturating_mul(std::mem::size_of::<Box<dyn Animation>>()),
        })?;
    for animation in animations {
        let Some(mut owned) = clone_declaration(animation.as_ref()) else {
            return Ok(None);
        };
        owned.update_rate_info(
            overrides.run_time,
            overrides.rate_func.cloned(),
            overrides.lag_ratio,
        );
        if let Some(frames) = overrides.run_time_frames {
            owned.state_mut().config.run_time_frames = Some(frames);
        }
        declared.push(owned);
    }
    if !declaration_play_supported(&declared) || declaration_budget(&declared).is_err() {
        return Ok(None);
    }
    let mut writer = Writer::with_limits(
        emission_schema(DECLARATION_SCHEMA, &declared),
        limits(max_bytes),
    );
    put_count(&mut writer, declared.len())?;
    for animation in &declared {
        put_native(&mut writer, stage, animation.as_ref(), false)?;
    }
    Ok(Some(writer.finish()?))
}

fn declaration_is_fresh(animation: &dyn Animation) -> bool {
    let state = animation.state();
    if state.starting_mobject().is_some()
        || !state.families().is_empty()
        || state.mobject_was_updating()
        || state.prepared_duration().is_some()
        || state.frame_units().is_some()
    {
        return false;
    }
    let any = animation as &dyn Any;
    if let Some(group) = any.downcast_ref::<AnimationGroup>() {
        group.declaration_is_fresh()
            && group
                .animations()
                .iter()
                .all(|child| declaration_is_fresh(child.as_ref()))
    } else if let Some(succession) = any.downcast_ref::<Succession>() {
        succession.declaration_is_fresh()
            && succession
                .animations()
                .iter()
                .all(|child| declaration_is_fresh(child.as_ref()))
    } else if let Some(matching) = any.downcast_ref::<TransformMatchingParts>() {
        matching.declaration_is_fresh()
            && matching
                .animations()
                .iter()
                .all(|child| declaration_is_fresh(child.as_ref()))
    } else if let Some(transform) = native_transform(animation) {
        transform.target_copy.is_none()
    } else if let Some(drawing) = any.downcast_ref::<DrawBorderThenFill>() {
        drawing.outline.is_none() && drawing.crossed.is_empty()
    } else if let Some(flash) = any.downcast_ref::<VShowPassingFlash>() {
        flash.widths.is_empty()
    } else if let Some(fade) = any.downcast_ref::<FadeTransform>() {
        fade.ending.is_none()
    } else {
        true
    }
}

/// Bind an entirely unprepared closed declaration and its exact planned frame
/// count. A future program segment can retain the fresh factory's carrier only
/// when it has no hidden begin, interpolation or timing state. No preparation,
/// rate evaluation, lifecycle hook or Stage mutation occurs here.
///
/// # Errors
/// The declaration's encoding errors or invalid exact timing.
pub fn fresh_declaration(
    stage: &Stage,
    animations: &[Box<dyn Animation>],
    overrides: DeclarationOverrides<'_>,
    fps: u32,
    max_bytes: usize,
) -> Result<Option<(Vec<u8>, i64)>, Error> {
    if !declaration_play_supported(animations)
        || !animations
            .iter()
            .all(|animation| declaration_is_fresh(animation.as_ref()))
    {
        return Ok(None);
    }
    let Some(bytes) = declaration_bytes(stage, animations, overrides, max_bytes)? else {
        return Ok(None);
    };
    let mut owned = Vec::with_capacity(animations.len());
    for animation in animations {
        let Some(mut clone) = clone_declaration(animation.as_ref()) else {
            return Ok(None);
        };
        clone.update_rate_info(
            overrides.run_time,
            overrides.rate_func.cloned(),
            overrides.lag_ratio,
        );
        if let Some(frames) = overrides.run_time_frames {
            clone.state_mut().config.run_time_frames = Some(frames);
        }
        owned.push(clone);
    }
    let duration = crate::frame::play_duration(&owned, fps)?;
    let frames = RationalFrameClock::new(fps)
        .map_err(AnimError::Clock)?
        .segment_duration(&duration)
        .map_err(AnimError::Clock)?
        .n_frames();
    Ok(Some((bytes, frames)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fmn_core::rng::RngRoot;
    use fmn_mobject::{Mobject, Snapshot};

    fn matching_transform_endpoints(stage: &mut Stage) -> (Mob, Mob) {
        let source = stage.add(Mobject::vector_from_points(&[
            [0.0, 0.0, 0.0],
            [0.5, 1.0, 0.0],
            [1.0, 0.0, 0.0],
        ]));
        stage.get_mut(source).unwrap().buffer.write_range(
            "fill_rgba",
            0,
            &[1.0, 0.0, 0.0, 1.0].repeat(3),
        );
        stage.add_to_scene(source).unwrap();
        let target = stage.copy_family(source).unwrap();
        (source, target)
    }

    #[test]
    fn resumed_transforms_recheck_automatic_locks_and_preserve_explicit_locks() {
        for persisted_stage in [false, true] {
            for explicit_lock in [false, true] {
                let mut stage = Stage::new();
                let (source, target) = matching_transform_endpoints(&mut stage);
                let source_handle = stage.snapshot_handle(source).unwrap();
                let target_handle = stage.snapshot_handle(target).unwrap();
                let mut animations: Vec<Box<dyn Animation>> = vec![Box::new(
                    Transform::new(source, target).with_config(AnimConfig {
                        run_time_frames: Some(4),
                        rate_func: RateFunc::linear(),
                        ..AnimConfig::default()
                    }),
                )];
                let mut clock = RationalFrameClock::new(4).unwrap();
                let mut open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
                crate::advance_play(
                    &mut stage,
                    &mut clock,
                    &RngRoot::from_seed(21),
                    &mut animations,
                    &mut open,
                    2,
                    &mut |_| {},
                )
                .unwrap();
                assert!(stage.get(source).unwrap().buffer.is_locked("fill_rgba"));
                if explicit_lock {
                    let buffer = &mut stage.get_mut(source).unwrap().buffer;
                    let keys: Vec<_> = buffer
                        .locked_keys()
                        .into_iter()
                        .map(str::to_owned)
                        .collect();
                    // An identical explicit request takes ownership of the
                    // whole set, including across durable continuation.
                    buffer.lock_data(keys.iter().map(String::as_str));
                }
                let bytes = capture(&stage, &clock, &animations, &open, MAX_BYTES)
                    .unwrap()
                    .unwrap();
                let mut resumed_stage = if persisted_stage {
                    let mut restored = Stage::new();
                    let snapshot =
                        Snapshot::from_bytes(&stage.snapshot_bytes().unwrap(), &restored).unwrap();
                    restored.restore(&snapshot.snapshot);
                    restored.set_time_from_clock(clock.now().to_f64());
                    restored
                } else {
                    // Reusing the live Stage keeps its automatic lock set;
                    // decoding the animation does not retain its old proofs.
                    stage
                };
                let source = resumed_stage
                    .resolve_snapshot_handle(source_handle.0, source_handle.1)
                    .unwrap();
                let target = resumed_stage
                    .resolve_snapshot_handle(target_handle.0, target_handle.1)
                    .unwrap();
                assert_eq!(
                    resumed_stage
                        .get(source)
                        .unwrap()
                        .buffer
                        .is_locked("fill_rgba"),
                    !persisted_stage || explicit_lock,
                    "only automatic locks are omitted from durable snapshots"
                );
                let (mut resumed, resumed_open) = restore(&resumed_stage, &clock, &bytes).unwrap();
                let view = resumed_stage
                    .get_mut(target)
                    .unwrap()
                    .buffer
                    .export_field_view("fill_rgba", true)
                    .unwrap();
                for (alpha, color, blended) in [
                    (0.5, [0.0, 1.0, 0.0, 1.0], [0.5, 0.5, 0.0, 1.0]),
                    (0.75, [0.0, 0.0, 1.0, 1.0], [0.25, 0.0, 0.75, 1.0]),
                ] {
                    for index in 0..3 {
                        assert!(view.write_foreign(index, "fill_rgba", &color));
                    }
                    resumed[0].interpolate(&mut resumed_stage, alpha);
                    let expected = if explicit_lock {
                        [1.0, 0.0, 0.0, 1.0]
                    } else {
                        blended
                    };
                    assert_eq!(
                        resumed_stage
                            .get(source)
                            .unwrap()
                            .buffer
                            .read_column("fill_rgba")
                            .unwrap(),
                        expected.repeat(3),
                        "persisted_stage={persisted_stage}, explicit_lock={explicit_lock}"
                    );
                }
                crate::finish_open_play(&mut resumed_stage, &mut resumed, resumed_open).unwrap();
            }
        }
    }

    #[test]
    fn rewound_succession_rechecks_matching_locks_after_transform_finish() {
        let mut stage = Stage::new();
        let (source, target) = matching_transform_endpoints(&mut stage);
        let last_target = stage.copy_family(source).unwrap();
        let member = |target| {
            Box::new(Transform::new(source, target).with_config(AnimConfig {
                rate_func: RateFunc::linear(),
                ..AnimConfig::default()
            })) as Box<dyn Animation>
        };
        let mut sequence = Succession::new(&mut stage, vec![member(target), member(last_target)])
            .unwrap()
            .with_rate_func(RateFunc::linear());
        sequence.prepare_timing(4).unwrap();
        sequence.begin(&mut stage).unwrap();
        sequence.interpolate(&mut stage, 0.75);
        assert!(sequence.playback[0].finished);
        assert!(sequence.deferred_error().is_none());
        let view = stage
            .get_mut(target)
            .unwrap()
            .buffer
            .export_field_view("fill_rgba", true)
            .unwrap();
        for (alpha, color, expected) in [
            (0.25, [0.0, 1.0, 0.0, 1.0], [0.5, 0.5, 0.0, 1.0]),
            (0.125, [0.0, 0.0, 1.0, 1.0], [0.75, 0.0, 0.25, 1.0]),
        ] {
            for index in 0..3 {
                assert!(view.write_foreign(index, "fill_rgba", &color));
            }
            // Replay restores the member's prepared buffer and locks without
            // calling begin again. Its previous finish already released the
            // animation's matching-field proofs.
            sequence.interpolate(&mut stage, alpha);
            assert!(sequence.deferred_error().is_none());
            assert_eq!(
                stage
                    .get(source)
                    .unwrap()
                    .buffer
                    .read_column("fill_rgba")
                    .unwrap(),
                expected.repeat(3)
            );
            assert!(sequence.playback[0].finished);
        }
        sequence.finish(&mut stage);
        assert!(sequence.deferred_error().is_none());
    }

    #[test]
    fn succession_retains_exact_cursor_when_its_seconds_projection_overflows() {
        let mut stage = Stage::new();
        let source = stage.add(Mobject::from_points(&[[0.0; 3]]));
        let first_target = stage.add(Mobject::from_points(&[[2.0, 1.0, 0.0]]));
        let last_target = stage.add(Mobject::from_points(&[[4.0, -1.0, 0.0]]));
        stage.add_to_scene(source).unwrap();
        let mut first = Transform::new(source, first_target);
        first.state_mut().config.run_time = 1.0e307;
        let mut last = Transform::new(source, last_target);
        last.state_mut().config.run_time = 1.0e307;
        let sequence = Succession::new(&mut stage, vec![Box::new(first), Box::new(last)])
            .unwrap()
            .with_run_time_frames(10);
        let mut animations: Vec<Box<dyn Animation>> = vec![Box::new(sequence)];
        let mut clock = RationalFrameClock::new(1000).unwrap();
        let rng = RngRoot::from_seed(19);
        let mut open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
        crate::advance_play(
            &mut stage,
            &mut clock,
            &rng,
            &mut animations,
            &mut open,
            8,
            &mut |_| {},
        )
        .unwrap();
        let sequence = (animations[0].as_ref() as &dyn Any)
            .downcast_ref::<Succession>()
            .unwrap();
        assert!(sequence.last_time.unwrap().is_infinite());
        assert!(sequence.last_exact_position.is_some());
        let bytes = capture(&stage, &clock, &animations, &open, MAX_BYTES)
            .unwrap()
            .unwrap();
        let mut restored = Stage::new();
        let snapshot = Snapshot::from_bytes(&stage.snapshot_bytes().unwrap(), &restored).unwrap();
        restored.restore(&snapshot.snapshot);
        restored.set_time_from_clock(clock.now().to_f64());
        let (mut resumed, mut cursor) = restore(&restored, &clock, &bytes).unwrap();
        assert_eq!(
            capture(&restored, &clock, &resumed, &cursor, MAX_BYTES)
                .unwrap()
                .unwrap(),
            bytes
        );
        let mut resumed_clock = clock;
        let mut direct_frames = Vec::new();
        let mut resumed_frames = Vec::new();
        crate::advance_play(
            &mut stage,
            &mut clock,
            &rng,
            &mut animations,
            &mut open,
            10,
            &mut |frame| {
                direct_frames.push((frame.metadata(), frame.state().to_bytes().unwrap()));
            },
        )
        .unwrap();
        crate::advance_play(
            &mut restored,
            &mut resumed_clock,
            &rng,
            &mut resumed,
            &mut cursor,
            10,
            &mut |frame| {
                resumed_frames.push((frame.metadata(), frame.state().to_bytes().unwrap()));
            },
        )
        .unwrap();
        assert_eq!(resumed_frames, direct_frames);
        crate::finish_open_play(&mut stage, &mut animations, open).unwrap();
        crate::finish_open_play(&mut restored, &mut resumed, cursor).unwrap();
        assert_eq!(
            restored.snapshot_bytes().unwrap(),
            stage.snapshot_bytes().unwrap()
        );
    }

    fn prepared_border() -> (Stage, DrawBorderThenFill) {
        let mut stage = Stage::new();
        let mob = stage.add(Mobject::vector_from_points(&[
            [0.0, 0.0, 0.0],
            [0.5, 0.0, 0.0],
            [1.0, 0.0, 0.0],
        ]));
        stage.add_to_scene(mob).unwrap();
        let mut animation = DrawBorderThenFill::new(mob);
        animation.prepare_timing(30).unwrap();
        animation.begin(&mut stage).unwrap();
        animation.interpolate(&mut stage, 0.75);
        (stage, animation)
    }

    fn decode_prepared(stage: &Stage, value: &dyn Animation) -> Result<bool, Error> {
        let mut writer = Writer::with_limits(SCHEMA, limits(MAX_BYTES));
        put_native(&mut writer, stage, value, true)?;
        let bytes = writer.finish()?;
        let mut reader = Reader::open(&bytes, SCHEMA, limits(MAX_BYTES), UnknownPolicy::Strict)?;
        let mut budget = Budget {
            remaining: MAX_BYTES,
            native_items: 0,
        };
        let decoded = get_native(&mut reader, stage, &mut budget, 30)?;
        reader.finish()?;
        prepared_valid(stage, decoded.as_ref(), 30)
    }

    #[test]
    fn border_continuation_rejects_forged_phase_members_and_geometry() {
        let (mut stage, animation) = prepared_border();
        assert!(decode_prepared(&stage, &animation).unwrap());
        let mut forged = animation.clone();
        forged.crossed = vec![animation.outline.unwrap()];
        assert!(!decode_prepared(&stage, &forged).unwrap());
        forged.crossed = vec![animation.state.mobject(); 2];
        assert!(decode_prepared(&stage, &forged).is_err());
        forged = animation.clone();
        forged.outline = Some(stage.add(Mobject::from_points(&[[0.0, 0.0, 0.0]])));
        assert!(!decode_prepared(&stage, &forged).unwrap());
        let foreign = Stage::new().add(Mobject::new());
        forged = animation.clone();
        forged.crossed = vec![foreign];
        assert!(decode_prepared(&stage, &forged).is_err());
    }

    #[test]
    fn border_continuation_binds_finite_representable_stroke_settings() {
        let (stage, animation) = prepared_border();
        for width in [f64::NAN, f64::INFINITY, -1.0, f64::from(f32::MAX) * 2.0] {
            let forged = animation.clone().with_stroke_width(width);
            assert!(decode_prepared(&stage, &forged).is_err());
        }
        let forged = animation
            .clone()
            .with_stroke_color(Some([1.0, f32::NAN, 0.0]));
        assert!(decode_prepared(&stage, &forged).is_err());
        let declared: Vec<Box<dyn Animation>> =
            vec![Box::new(DrawBorderThenFill::new(animation.state.mobject()))];
        let first = declaration_bytes(
            &stage,
            &declared,
            DeclarationOverrides::default(),
            MAX_BYTES,
        )
        .unwrap()
        .unwrap();
        let changed: Vec<Box<dyn Animation>> = vec![Box::new(
            DrawBorderThenFill::new(animation.state.mobject()).with_stroke_width(3.0),
        )];
        let second =
            declaration_bytes(&stage, &changed, DeclarationOverrides::default(), MAX_BYTES)
                .unwrap()
                .unwrap();
        assert_ne!(first, second);
    }

    fn indication_family() -> (Stage, Mob) {
        let mut stage = Stage::new();
        let root = stage.add(Mobject::vector_from_points(&[]));
        for x in [0.0, 2.0, 4.0] {
            let child = stage.add(Mobject::vector_from_points(&[
                [x, 0.0, 0.0],
                [x + 0.5, 1.0, 0.0],
                [x + 1.0, 0.0, 0.0],
            ]));
            stage
                .get_mut(child)
                .unwrap()
                .buffer
                .write_range("stroke_width", 0, &[2.0, 4.0, 3.0]);
            stage.attach(root, child).unwrap();
            let grandchild = stage.add(Mobject::from_points(&[[x, -1.0, 0.0]]));
            stage.attach(child, grandchild).unwrap();
        }
        stage.add_to_scene(root).unwrap();
        (stage, root)
    }

    fn motion_scene(kind: u8, nested: bool, remover: bool) -> (Stage, Vec<Box<dyn Animation>>) {
        let (mut stage, root) = indication_family();
        let mut animation: Box<dyn Animation> = if matches!(kind, 0 | 4..=7) {
            let path = stage.add(Mobject::vector_from_points(&[
                [-3.0, 0.0, 0.0],
                [-1.0, 3.0, 0.0],
                [1.0, 0.0, 0.0],
                [2.0, -2.0, 0.0],
                [4.0, 1.0, 0.0],
            ]));
            stage.shift(path, [0.100_000_000_003, 0.200_000_000_007, 0.0]);
            if kind == 0 {
                let captured = fmn_mobject::path_sampling::PathSampler::default()
                    .observe(&stage, path)
                    .unwrap();
                // The continuation owns the exact observation, not a dependency
                // on whatever now occupies the original path's arena slot.
                stage.shift(path, [100.0, 100.0, 0.0]);
                stage.delete(path).unwrap();
                Box::new(MoveAlongPath::from_observation(root, captured))
            } else if kind == 6 {
                stage.add_to_scene(path).unwrap();
                Box::new(MoveAlongPath::new(path, path))
            } else if kind == 7 {
                let follower = stage.copy_family(root).unwrap();
                stage.shift(follower, [1.0, 0.5, 0.0]);
                stage.add_to_scene(follower).unwrap();
                Box::new(
                    AnimationGroup::new(
                        &mut stage,
                        vec![
                            Box::new(MoveAlongPath::new(root, path)),
                            Box::new(MoveAlongPath::new(follower, path)),
                        ],
                    )
                    .unwrap(),
                )
            } else {
                Box::new(MoveAlongPath::new(root, path))
            }
        } else if kind == 3 {
            let builder = root
                .animate()
                .set_anim_args(fmn_mobject::AnimateArgs {
                    path_arc: Some(0.75),
                    lag_ratio: Some(0.2),
                    ..fmn_mobject::AnimateArgs::default()
                })
                .unwrap()
                .shift([2.75, -1.25, 0.0])
                .unwrap()
                .scale(0.6)
                .unwrap()
                .set_opacity(0.4)
                .unwrap();
            crate::prepare_animation(builder, &mut stage).unwrap()
        } else {
            let target = stage.copy_family(root).unwrap();
            stage.shift(target, [2.75, -1.25, 0.0]);
            let fade = if kind == 1 {
                crate::fade_transform(&mut stage, root, target)
            } else {
                crate::fade_transform_pieces(&mut stage, root, target)
            }
            .unwrap()
            .with_stretch(false)
            .with_dim_to_match(0);
            Box::new(fade)
        };
        animation.state_mut().config.run_time_frames = Some(13);
        animation.state_mut().config.rate_func =
            RateFunc::Catalog(fmn_core::rate::CatalogRate::ThereAndBack);
        animation.state_mut().config.final_alpha_value = 0.375;
        animation.state_mut().config.remover = remover;
        animation.state_mut().config.suspend_mobject_updating = true;
        if kind == 5 {
            let target = stage.copy_family(root).unwrap();
            stage.shift(target, [-1.7, 0.3, 0.0]);
            let first = Transform::new(root, target).with_config(AnimConfig {
                run_time_frames: Some(4),
                ..AnimConfig::default()
            });
            animation =
                Box::new(Succession::new(&mut stage, vec![Box::new(first), animation]).unwrap());
            animation.state_mut().config.run_time_frames = Some(13);
        }
        if nested {
            animation = Box::new(AnimationGroup::new(&mut stage, vec![animation]).unwrap());
            animation = Box::new(AnimationGroup::new(&mut stage, vec![animation]).unwrap());
        }
        (stage, vec![animation])
    }

    fn assert_motion_continuations(kinds: &[u8]) {
        let rng = RngRoot::from_seed(17);
        for &kind in kinds {
            for nested in [false, true] {
                for remover in [false, true] {
                    for boundary in [0, 1, 6, 12, 13] {
                        let (mut stage, mut animations) = motion_scene(kind, nested, remover);
                        let mut clock = RationalFrameClock::new(30).unwrap();
                        clock.advance_frames(5).unwrap();
                        stage.set_time_from_clock(clock.now().to_f64());
                        let mut open =
                            crate::open_play(&mut stage, &clock, &mut animations).unwrap();
                        crate::advance_play(
                            &mut stage,
                            &mut clock,
                            &rng,
                            &mut animations,
                            &mut open,
                            boundary,
                            &mut |_| {},
                        )
                        .unwrap();
                        let checkpoint = capture(&stage, &clock, &animations, &open, MAX_BYTES)
                            .unwrap()
                            .unwrap_or_else(|| panic!(
                                "closed motion carrier: kind={kind}, nested={nested}, remover={remover}, boundary={boundary}"
                            ));
                        let snapshot = stage.snapshot().to_bytes().unwrap();
                        let mut resumed_stage = Stage::new();
                        let decoded = Snapshot::from_bytes(&snapshot, &resumed_stage).unwrap();
                        resumed_stage.restore(&decoded.snapshot);
                        resumed_stage.set_time_from_clock(clock.now().to_f64());
                        let mut resumed_clock = clock;
                        let (mut resumed, mut resumed_open) =
                            restore(&resumed_stage, &resumed_clock, &checkpoint).unwrap();
                        // Decode cannot run begin, rebuild ghosts, or save a
                        // new source. All prepared state survives byte-for-byte.
                        assert_eq!(resumed_stage.snapshot().to_bytes().unwrap(), snapshot);
                        assert_eq!(
                            capture(
                                &resumed_stage,
                                &resumed_clock,
                                &resumed,
                                &resumed_open,
                                MAX_BYTES
                            )
                            .unwrap()
                            .unwrap(),
                            checkpoint
                        );
                        let mut serial_frames = Vec::new();
                        let mut resumed_frames = Vec::new();
                        crate::advance_play(
                            &mut stage,
                            &mut clock,
                            &rng,
                            &mut animations,
                            &mut open,
                            13,
                            &mut |packet| {
                                serial_frames
                                    .push((packet.metadata(), packet.state().to_bytes().unwrap()));
                            },
                        )
                        .unwrap();
                        crate::advance_play(
                            &mut resumed_stage,
                            &mut resumed_clock,
                            &rng,
                            &mut resumed,
                            &mut resumed_open,
                            13,
                            &mut |packet| {
                                resumed_frames
                                    .push((packet.metadata(), packet.state().to_bytes().unwrap()));
                            },
                        )
                        .unwrap();
                        assert_eq!(
                            serial_frames, resumed_frames,
                            "kind={kind}, nested={nested}, remover={remover}, boundary={boundary}"
                        );
                        crate::finish_open_play(&mut stage, &mut animations, open).unwrap();
                        crate::finish_open_play(&mut resumed_stage, &mut resumed, resumed_open)
                            .unwrap();
                        assert_eq!(
                            stage.snapshot().to_bytes().unwrap(),
                            resumed_stage.snapshot().to_bytes().unwrap(),
                            "cleanup kind={kind}, nested={nested}, remover={remover}, boundary={boundary}"
                        );
                        assert_eq!(clock.now(), resumed_clock.now());
                    }
                }
            }
        }
    }

    #[test]
    fn captured_motion_and_crossfades_resume_every_remaining_sample_and_cleanup() {
        assert_motion_continuations(&[0, 1, 2]);
    }

    #[test]
    fn method_continuations_resume_every_remaining_sample_and_cleanup() {
        assert_motion_continuations(&[3]);
    }

    #[test]
    fn live_path_motion_resumes_native_groups_and_shared_sources() {
        assert_motion_continuations(&[4, 6, 7]);
    }

    #[test]
    fn live_path_successions_keep_the_existing_non_replayable_fallback() {
        let (mut stage, mut animations) = motion_scene(5, false, false);
        let clock = RationalFrameClock::new(30).unwrap();
        let open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
        let before = stage.snapshot_bytes().unwrap();
        assert!(
            capture(&stage, &clock, &animations, &open, MAX_BYTES)
                .unwrap()
                .is_none()
        );
        assert_eq!(stage.snapshot_bytes().unwrap(), before);
    }

    #[test]
    fn live_path_capture_refuses_callback_rates_source_updaters_and_views() {
        for case in 0..4 {
            let (mut stage, mut animations) = motion_scene(4, false, false);
            let motion = (animations[0].as_mut() as &mut dyn Any)
                .downcast_mut::<MoveAlongPath>()
                .unwrap();
            let path = motion.live_path().unwrap();
            if case == 0 {
                motion.state_mut().config.rate_func = RateFunc::Base(|alpha| alpha * alpha);
            }
            if matches!(case, 1 | 2) {
                stage.add_dt_updater(path, |_, _, _| {}, false).unwrap();
                if case == 2 {
                    stage.suspend_updating(path, true);
                }
            }
            let view = (case == 3).then(|| {
                stage
                    .get_mut(path)
                    .unwrap()
                    .buffer
                    .export_field_view("point", true)
                    .unwrap()
            });
            let clock = RationalFrameClock::new(30).unwrap();
            let open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
            let before = stage.snapshot_bytes().unwrap();
            assert!(
                capture(&stage, &clock, &animations, &open, MAX_BYTES)
                    .unwrap()
                    .is_none(),
                "case={case}"
            );
            assert_eq!(stage.snapshot_bytes().unwrap(), before);
            drop(view);
        }
    }

    #[test]
    fn live_path_declarations_bind_the_source_without_claiming_frame_purity() {
        let (mut stage, animations) = motion_scene(4, false, false);
        let motion = (animations[0].as_ref() as &dyn Any)
            .downcast_ref::<MoveAlongPath>()
            .unwrap();
        let other_path = stage.copy_family(motion.live_path().unwrap()).unwrap();
        let other: Vec<Box<dyn Animation>> = vec![Box::new(
            MoveAlongPath::new(motion.state().mobject(), other_path)
                .with_config(motion.state().config.clone()),
        )];
        let before = stage.snapshot_bytes().unwrap();
        let declared = fresh_declaration(
            &stage,
            &animations,
            DeclarationOverrides::default(),
            30,
            MAX_BYTES,
        )
        .unwrap()
        .unwrap();
        let changed = fresh_declaration(
            &stage,
            &other,
            DeclarationOverrides::default(),
            30,
            MAX_BYTES,
        )
        .unwrap()
        .unwrap();
        assert_eq!(declared.1, 13);
        assert_ne!(
            declared.0, changed.0,
            "equal geometry does not erase live handle identity"
        );
        assert_eq!(
            Reader::open(
                &declared.0,
                DECLARATION_SCHEMA,
                limits(MAX_BYTES),
                UnknownPolicy::Strict
            )
            .unwrap()
            .version(),
            (1, 8)
        );
        assert!(
            Reader::open(
                &declared.0,
                Schema {
                    minor: 7,
                    ..DECLARATION_SCHEMA
                },
                limits(MAX_BYTES),
                UnknownPolicy::Strict
            )
            .is_err()
        );
        assert!(!native_preparation_supported(animations[0].as_ref()));
        assert!(clone_for_native_preparation(animations[0].as_ref()).is_none());
        assert_eq!(stage.snapshot_bytes().unwrap(), before);
    }

    #[test]
    fn live_path_decoder_enforces_version_handle_generation_and_document_budget() {
        let (mut stage, mut animations) = motion_scene(4, false, false);
        let clock = RationalFrameClock::new(30).unwrap();
        let open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
        let before = stage.snapshot_bytes().unwrap();
        let checkpoint = capture(&stage, &clock, &animations, &open, MAX_BYTES)
            .unwrap()
            .unwrap();
        assert!(capture(&stage, &clock, &animations, &open, 64).is_err());
        let mut writer = Writer::with_limits(Schema { minor: 7, ..SCHEMA }, limits(MAX_BYTES));
        writer.put_u32(clock.fps()).put_i64(0).put_i64(0).put_u32(1);
        let mut remaining = MAX_ITEMS;
        put_closed_node(
            &mut writer,
            &stage,
            animations[0].as_ref(),
            ContinuationPhase::Prepared,
            0,
            &mut remaining,
        )
        .unwrap();
        assert!(matches!(
            restore(&stage, &clock, &writer.finish().unwrap()),
            Err(Error::Invalid("live path motion requires FMPC minor 8"))
        ));
        assert_eq!(stage.snapshot_bytes().unwrap(), before);

        let motion = (animations[0].as_ref() as &dyn Any)
            .downcast_ref::<MoveAlongPath>()
            .unwrap();
        let path = motion.live_path().unwrap();
        let old = stage.snapshot_handle(path).unwrap();
        stage.delete(path).unwrap();
        let replacement = stage.add(Mobject::from_points(&[[0.0; 3]]));
        let replacement = stage.snapshot_handle(replacement).unwrap();
        assert_eq!(old.0, replacement.0);
        assert_ne!(old.1, replacement.1);
        let changed = stage.snapshot_bytes().unwrap();
        assert!(matches!(
            restore(&stage, &clock, &checkpoint),
            Err(Error::Invalid(
                "prepared handle is absent from the restored snapshot"
            ))
        ));
        assert_eq!(stage.snapshot_bytes().unwrap(), changed);
    }

    #[test]
    fn method_declarations_use_the_existing_transform_carrier_without_mutating_the_stage() {
        let (stage, animations) = motion_scene(3, false, false);
        let animation = &animations[0];
        let method = (animation.as_ref() as &dyn Any)
            .downcast_ref::<MethodAnimation>()
            .expect("the actual builder front door must produce MethodAnimation");
        let transform: Vec<Box<dyn Animation>> = vec![Box::new(
            Transform::new(method.state().mobject(), method.target())
                .with_config(method.state().config.clone())
                .with_path_arc(0.75, [0.0, 0.0, 1.0]),
        )];
        let before = stage.snapshot().to_bytes().unwrap();
        let actual = fresh_declaration(
            &stage,
            &animations,
            DeclarationOverrides::default(),
            30,
            MAX_BYTES,
        )
        .unwrap()
        .expect("a future method play has a closed declaration");
        let expected = fresh_declaration(
            &stage,
            &transform,
            DeclarationOverrides::default(),
            30,
            MAX_BYTES,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            actual, expected,
            "the complete existing wire carrier is reused"
        );
        assert_eq!(actual.1, 13);
        assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
        assert_eq!(
            Reader::open(
                &actual.0,
                DECLARATION_SCHEMA,
                limits(MAX_BYTES),
                UnknownPolicy::Strict,
            )
            .unwrap()
            .version(),
            (1, 2),
            "method plays need no new wire version"
        );
    }

    #[test]
    fn method_declarations_admit_fresh_nested_groups_but_reject_prepared_state() {
        for nested in [false, true] {
            let (mut stage, mut animations) = motion_scene(3, nested, false);
            let before = stage.snapshot().to_bytes().unwrap();
            assert!(
                fresh_declaration(
                    &stage,
                    &animations,
                    DeclarationOverrides::default(),
                    30,
                    MAX_BYTES,
                )
                .unwrap()
                .is_some()
            );
            assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
            let clock = RationalFrameClock::new(30).unwrap();
            let open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
            let prepared = stage.snapshot().to_bytes().unwrap();
            assert!(
                fresh_declaration(
                    &stage,
                    &animations,
                    DeclarationOverrides::default(),
                    30,
                    MAX_BYTES,
                )
                .unwrap()
                .is_none(),
                "prepared method state cannot be mistaken for a future factory value"
            );
            assert_eq!(stage.snapshot().to_bytes().unwrap(), prepared);
            crate::finish_open_play(&mut stage, &mut animations, open).unwrap();
        }
    }

    fn matching_scene(
        align_root: bool,
        nested: bool,
    ) -> (Stage, Vec<Box<dyn Animation>>, Mob, Mob) {
        let mut stage = Stage::new();
        let source = stage.add(Mobject::vector_from_points(&[]));
        let target = stage.add(Mobject::vector_from_points(if align_root {
            &[[0.0, 0.0, 0.0], [0.5, 1.0, 0.0], [1.0, 0.0, 0.0]]
        } else {
            &[]
        }));
        let first = stage.add(Mobject::vector_from_points(&[
            [-1.0, 0.0, 0.0],
            [-0.5, 1.0, 0.0],
            [0.0, 0.0, 0.0],
        ]));
        let matched = stage.copy_family(first).unwrap();
        stage.shift(matched, [2.0, 0.5, 0.0]);
        stage.attach(source, first).unwrap();
        stage.attach(target, matched).unwrap();
        if !align_root {
            let disappearing = stage.add(Mobject::vector_from_points(&[
                [1.0, 0.0, 0.0],
                [1.5, 0.0, 0.0],
                [2.0, 0.0, 0.0],
            ]));
            let appearing = stage.add(Mobject::vector_from_points(&[
                [1.0, -1.0, 0.0],
                [1.5, 1.0, 0.0],
                [2.0, -1.0, 0.0],
                [2.5, -2.0, 0.0],
                [3.0, -1.0, 0.0],
            ]));
            stage.attach(source, disappearing).unwrap();
            stage.attach(target, appearing).unwrap();
        }
        stage.add_to_scene(source).unwrap();
        let pair = if align_root {
            (source, target)
        } else {
            (first, matched)
        };
        let mut animation: Box<dyn Animation> = Box::new(
            TransformMatchingParts::with_config(
                &mut stage,
                source,
                target,
                &[pair],
                crate::MatchingPartsConfig {
                    lag_ratio: 0.2,
                    rate_func: RateFunc::Catalog(fmn_core::rate::CatalogRate::ThereAndBack),
                    ..crate::MatchingPartsConfig::default()
                },
            )
            .unwrap(),
        );
        animation.state_mut().config.run_time_frames = Some(13);
        animation.state_mut().config.final_alpha_value = 0.35;
        if nested {
            animation = Box::new(AnimationGroup::new(&mut stage, vec![animation]).unwrap());
            animation = Box::new(AnimationGroup::new(&mut stage, vec![animation]).unwrap());
        }
        (stage, vec![animation], source, target)
    }

    fn matching_leaf(animation: &dyn Animation) -> &TransformMatchingParts {
        let any = animation as &dyn Any;
        if let Some(matching) = any.downcast_ref::<TransformMatchingParts>() {
            matching
        } else {
            matching_leaf(any.downcast_ref::<AnimationGroup>().unwrap().animations()[0].as_ref())
        }
    }

    #[test]
    fn matching_continuations_preserve_every_sample_and_pending_target_publication() {
        let rng = RngRoot::from_seed(27);
        for align_root in [false, true] {
            for nested in [false, true] {
                for boundary in [0, 1, 6, 12, 13] {
                    let (mut stage, mut animations, source, target) =
                        matching_scene(align_root, nested);
                    let source_id = stage.snapshot_handle(source).unwrap();
                    let target_id = stage.snapshot_handle(target).unwrap();
                    assert!(!native_preparation_supported(animations[0].as_ref()));
                    let mut clock = RationalFrameClock::new(30).unwrap();
                    clock.advance_frames(5).unwrap();
                    stage.set_time_from_clock(clock.now().to_f64());
                    let mut open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
                    assert!(!stage.has_padding_sources());
                    if align_root {
                        assert!(
                            matching_leaf(animations[0].as_ref())
                                .validate_begin(&stage)
                                .is_err()
                        );
                    }
                    crate::advance_play(
                        &mut stage,
                        &mut clock,
                        &rng,
                        &mut animations,
                        &mut open,
                        boundary,
                        &mut |_| {},
                    )
                    .unwrap();
                    let checkpoint = capture(&stage, &clock, &animations, &open, MAX_BYTES)
                        .unwrap()
                        .expect("prepared shape matching has a complete native carrier");
                    assert_eq!(
                        Reader::open(
                            &checkpoint,
                            SCHEMA,
                            limits(MAX_BYTES),
                            UnknownPolicy::Strict
                        )
                        .unwrap()
                        .version(),
                        (1, 6)
                    );
                    let snapshot = stage.snapshot().to_bytes().unwrap();
                    let mut resumed_stage = Stage::new();
                    let decoded = Snapshot::from_bytes(&snapshot, &resumed_stage).unwrap();
                    resumed_stage.restore(&decoded.snapshot);
                    resumed_stage.set_time_from_clock(clock.now().to_f64());
                    let mut resumed_clock = clock;
                    let (mut resumed, mut resumed_open) =
                        restore(&resumed_stage, &resumed_clock, &checkpoint).unwrap();
                    assert_eq!(resumed_stage.snapshot().to_bytes().unwrap(), snapshot);
                    assert_eq!(
                        capture(
                            &resumed_stage,
                            &resumed_clock,
                            &resumed,
                            &resumed_open,
                            MAX_BYTES
                        )
                        .unwrap()
                        .unwrap(),
                        checkpoint,
                    );
                    let mut expected_frames = Vec::new();
                    let mut actual_frames = Vec::new();
                    crate::advance_play(
                        &mut stage,
                        &mut clock,
                        &rng,
                        &mut animations,
                        &mut open,
                        13,
                        &mut |packet| {
                            expected_frames
                                .push((packet.metadata(), packet.state().to_bytes().unwrap()))
                        },
                    )
                    .unwrap();
                    crate::advance_play(
                        &mut resumed_stage,
                        &mut resumed_clock,
                        &rng,
                        &mut resumed,
                        &mut resumed_open,
                        13,
                        &mut |packet| {
                            actual_frames
                                .push((packet.metadata(), packet.state().to_bytes().unwrap()))
                        },
                    )
                    .unwrap();
                    assert_eq!(
                        actual_frames, expected_frames,
                        "aligned={align_root}, nested={nested}, boundary={boundary}"
                    );
                    crate::finish_open_play(&mut stage, &mut animations, open).unwrap();
                    crate::finish_open_play(&mut resumed_stage, &mut resumed, resumed_open)
                        .unwrap();
                    assert_eq!(
                        stage.snapshot().to_bytes().unwrap(),
                        resumed_stage.snapshot().to_bytes().unwrap()
                    );
                    assert_eq!(clock.now(), resumed_clock.now());
                    assert!(stage.roots().contains(&target));
                    assert!(!stage.roots().contains(&source));
                    let restored_target = resumed_stage
                        .resolve_snapshot_handle(target_id.0, target_id.1)
                        .unwrap();
                    let restored_source = resumed_stage
                        .resolve_snapshot_handle(source_id.0, source_id.1)
                        .unwrap();
                    assert!(resumed_stage.roots().contains(&restored_target));
                    assert!(!resumed_stage.roots().contains(&restored_source));
                }
            }
        }
    }

    #[test]
    fn matching_continuations_reject_forged_original_family_manifests() {
        let (mut stage, mut animations, _, _) = matching_scene(false, false);
        let unrelated = stage.add(Mobject::new());
        let clock = RationalFrameClock::new(30).unwrap();
        let _open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
        let matching = matching_leaf(animations[0].as_ref());
        let before = stage.snapshot().to_bytes().unwrap();
        for case in 0..9 {
            let [(source_root, source_rows), (target_root, target_rows)] =
                matching.declaration_families();
            let mut source = (source_root, source_rows.to_vec());
            let mut target = (target_root, target_rows.to_vec());
            match case {
                0 => source.1.clear(),
                1 => source.1[0].0 = target.0,
                2 => source.1.push(source.1[0].clone()),
                3 => source.1[0].1.push(unrelated),
                4 => source.1.last_mut().unwrap().1.push(source.0),
                5 => {
                    let child = source.1[0].1[0];
                    source.1[0].1.push(child);
                }
                6 => target = source.clone(),
                7 => {
                    source.0 = matching.state().mobject();
                    source.1[0].0 = source.0;
                }
                8 => source.1.push((unrelated, Vec::new(), true)),
                _ => unreachable!(),
            }
            let group = matching.declaration_group();
            let children = group
                .animations()
                .iter()
                .map(|child| clone_native(child.as_ref()).unwrap())
                .collect();
            let bad = TransformMatchingParts::from_continuation(
                group.clone_for_continuation(children),
                source,
                target,
            );
            assert!(
                !matches!(decode_prepared(&stage, &bad), Ok(true)),
                "forged matching manifest case={case}"
            );
            assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
        }
    }

    #[test]
    fn matching_continuation_wire_requires_its_version_and_bounded_live_inventory() {
        let (mut stage, mut animations, _, _) = matching_scene(false, false);
        let clock = RationalFrameClock::new(30).unwrap();
        let _open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
        let matching = matching_leaf(animations[0].as_ref());
        let before = stage.snapshot().to_bytes().unwrap();
        for (minor, allowance) in [(5, MAX_BYTES), (6, 16)] {
            let mut writer = Writer::with_limits(Schema { minor, ..SCHEMA }, limits(MAX_BYTES));
            put_native(&mut writer, &stage, matching, true).unwrap();
            let bytes = writer.finish().unwrap();
            let mut reader =
                Reader::open(&bytes, SCHEMA, limits(MAX_BYTES), UnknownPolicy::Strict).unwrap();
            let mut budget = Budget {
                remaining: allowance,
                native_items: 0,
            };
            assert!(get_native(&mut reader, &stage, &mut budget, 30).is_err());
        }
        // A future succession declaration is still not a prepared carrier,
        // even when enclosed in the new active document version.
        let mut writer = Writer::with_limits(SCHEMA, limits(MAX_BYTES));
        writer.put_u8(12);
        let bytes = writer.finish().unwrap();
        let mut reader =
            Reader::open(&bytes, SCHEMA, limits(MAX_BYTES), UnknownPolicy::Strict).unwrap();
        let mut budget = Budget {
            remaining: MAX_BYTES,
            native_items: 0,
        };
        assert!(get_native(&mut reader, &stage, &mut budget, 30).is_err());

        let (root, rows) = matching.declaration_families()[0];
        let (slot, generation) = stage.snapshot_handle(root).unwrap();
        for case in 0..4 {
            let mut writer = Writer::with_limits(SCHEMA, limits(MAX_BYTES));
            match case {
                0 => {
                    writer.put_u32(slot).put_u32(generation.wrapping_add(1));
                }
                1 => {
                    put_mob(&mut writer, &stage, root).unwrap();
                    writer.put_u32(MAX_ITEMS as u32 + 1);
                }
                2 => {
                    put_mob(&mut writer, &stage, root).unwrap();
                    writer.put_u32(1);
                    put_mob(&mut writer, &stage, root).unwrap();
                    writer.put_bool(true).put_u32(MAX_ITEMS as u32 + 1);
                }
                3 => put_matching_family(&mut writer, &stage, root, rows).unwrap(),
                _ => unreachable!(),
            }
            let bytes = writer.finish().unwrap();
            let mut reader =
                Reader::open(&bytes, SCHEMA, limits(MAX_BYTES), UnknownPolicy::Strict).unwrap();
            let mut budget = Budget {
                remaining: if case == 3 { 16 } else { MAX_BYTES },
                native_items: 0,
            };
            assert!(
                get_matching_family(&mut reader, &stage, &mut budget).is_err(),
                "case={case}"
            );
            assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
        }
    }

    fn future_succession(
        swap: bool,
        nested: bool,
        path_arc: f64,
    ) -> (Stage, Vec<Box<dyn Animation>>) {
        let mut stage = Stage::new();
        let source = stage.add(Mobject::vector_from_points(&[
            [0.0, 0.0, 0.0],
            [0.5, 1.0, 0.0],
            [1.0, 0.0, 0.0],
        ]));
        stage.add_to_scene(source).unwrap();
        let first = stage.copy_family(source).unwrap();
        let second = stage.copy_family(source).unwrap();
        stage.shift(first, [2.0, 1.0, 0.0]);
        stage.shift(second, [-1.0, -2.0, 0.0]);
        let mut children: Vec<Box<dyn Animation>> = vec![
            Box::new(
                Transform::new(source, first)
                    .with_config(AnimConfig {
                        run_time_frames: Some(5),
                        ..AnimConfig::default()
                    })
                    .with_path_arc(path_arc, [0.0, 0.0, 1.0]),
            ),
            Box::new(Transform::new(source, second).with_config(AnimConfig {
                run_time_frames: Some(7),
                ..AnimConfig::default()
            })),
        ];
        if swap {
            children.swap(0, 1);
        }
        let mut animation: Box<dyn Animation> =
            Box::new(Succession::new(&mut stage, children).unwrap());
        if nested {
            animation = Box::new(AnimationGroup::new(&mut stage, vec![animation]).unwrap());
        }
        (stage, vec![animation])
    }

    #[test]
    fn succession_decoder_refuses_inconsistent_history_without_repairing_live_state() {
        for case in 0..8 {
            let (mut stage, mut animations) = future_succession(false, false, 0.75);
            let mut clock = RationalFrameClock::new(30).unwrap();
            let mut open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
            crate::advance_play(
                &mut stage,
                &mut clock,
                &RngRoot::from_seed(11),
                &mut animations,
                &mut open,
                7,
                &mut |_| {},
            )
            .unwrap();
            let sequence = (animations[0].as_mut() as &mut dyn Any)
                .downcast_mut::<Succession>()
                .unwrap();
            assert_eq!(sequence.playback.len(), 2);
            match case {
                0 => sequence.playback[0].prepared = None,
                1 => sequence.playback[0].completed = None,
                2 => sequence.playback[0].finished = false,
                3 => sequence.active = 0,
                4 => sequence.replayable = false,
                5 => sequence.last_time = None,
                6 => {
                    sequence.playback[0].before = Some(MemberCheckpoint {
                        primary: stage.checkpoint_family(sequence.group()).unwrap(),
                        detached: Vec::new(),
                    })
                }
                7 => stage.set_animating_status(sequence.group(), false, false),
                _ => unreachable!(),
            }
            let before = stage.snapshot_bytes().unwrap();
            // Bypass capture admission to produce checksum-valid hostile
            // documents. Decode must reject the actual history/phase, not
            // merely a damaged envelope or a stale arena handle.
            let mut writer = Writer::with_limits(SCHEMA, limits(MAX_BYTES));
            writer
                .put_u32(clock.fps())
                .put_i64(open.report().base_frame)
                .put_i64(open.stepped());
            put_count(&mut writer, 1).unwrap();
            let mut remaining = MAX_ITEMS;
            put_closed_node(
                &mut writer,
                &stage,
                animations[0].as_ref(),
                ContinuationPhase::Prepared,
                0,
                &mut remaining,
            )
            .unwrap();
            assert!(
                restore(&stage, &clock, &writer.finish().unwrap()).is_err(),
                "case {case}"
            );
            assert_eq!(stage.snapshot_bytes().unwrap(), before, "case {case}");
        }
    }

    #[test]
    fn succession_decoder_binds_detached_reveal_history_to_original_members() {
        for case in 0..3 {
            let mut stage = Stage::new();
            let root = stage.add(Mobject::vector_from_points(&[]));
            let child = stage.add(Mobject::vector_from_points(&[[0.0, 0.0, 0.0]]));
            let second = stage.add(Mobject::vector_from_points(&[[1.0, 0.0, 0.0]]));
            let unrelated = stage.add(Mobject::vector_from_points(&[[9.0, 0.0, 0.0]]));
            stage.attach(root, child).unwrap();
            stage.attach(root, second).unwrap();
            let reveal = crate::show_increasing_subsets(&stage, root).unwrap();
            let succession = Succession::new(&mut stage, vec![Box::new(reveal)]).unwrap();
            let mut animations: Vec<Box<dyn Animation>> = vec![Box::new(succession)];
            let clock = RationalFrameClock::new(30).unwrap();
            let open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
            assert!(
                capture(&stage, &clock, &animations, &open, MAX_BYTES)
                    .unwrap()
                    .is_some()
            );
            let sequence = (animations[0].as_mut() as &mut dyn Any)
                .downcast_mut::<Succession>()
                .unwrap();
            let prepared = sequence.playback[0].prepared.as_mut().unwrap();
            assert_eq!(prepared.detached.len(), 2);
            match case {
                0 => prepared
                    .detached
                    .push(stage.checkpoint_family(unrelated).unwrap()),
                1 => {
                    // Even an allowed supplemental root cannot smuggle in an
                    // unrelated descendant absent from its original manifest.
                    let saved = stage.snapshot();
                    stage.attach(child, unrelated).unwrap();
                    prepared.detached[0] = stage.checkpoint_family(child).unwrap();
                    stage.restore(&saved);
                }
                2 => prepared.detached.clear(),
                _ => unreachable!(),
            }
            let before = stage.snapshot_bytes().unwrap();
            let mut writer = Writer::with_limits(SCHEMA, limits(MAX_BYTES));
            writer
                .put_u32(clock.fps())
                .put_i64(open.report().base_frame)
                .put_i64(open.stepped());
            put_count(&mut writer, 1).unwrap();
            let mut remaining = MAX_ITEMS;
            put_closed_node(
                &mut writer,
                &stage,
                animations[0].as_ref(),
                ContinuationPhase::Prepared,
                0,
                &mut remaining,
            )
            .unwrap();
            assert!(
                restore(&stage, &clock, &writer.finish().unwrap()).is_err(),
                "case {case}"
            );
            assert_eq!(stage.snapshot_bytes().unwrap(), before, "case {case}");
        }
    }

    #[test]
    fn future_successions_bind_order_path_and_exact_timing_without_initializing_children() {
        for nested in [false, true] {
            let (stage, animations) = future_succession(false, nested, 0.75);
            let before = stage.snapshot().to_bytes().unwrap();
            let declaration = fresh_declaration(
                &stage,
                &animations,
                DeclarationOverrides::default(),
                30,
                MAX_BYTES,
            )
            .unwrap()
            .expect("an untouched native succession is a closed future declaration");
            assert_eq!(declaration.1, 12);
            assert_eq!(
                Reader::open(
                    &declaration.0,
                    DECLARATION_SCHEMA,
                    limits(MAX_BYTES),
                    UnknownPolicy::Strict,
                )
                .unwrap()
                .version(),
                (1, 6)
            );
            assert!(
                Reader::open(
                    &declaration.0,
                    Schema {
                        minor: 5,
                        ..DECLARATION_SCHEMA
                    },
                    limits(MAX_BYTES),
                    UnknownPolicy::Strict,
                )
                .is_err()
            );
            assert_eq!(
                fresh_declaration(
                    &stage,
                    &animations,
                    DeclarationOverrides::default(),
                    30,
                    MAX_BYTES,
                )
                .unwrap()
                .unwrap(),
                declaration
            );
            let override_declaration = fresh_declaration(
                &stage,
                &animations,
                DeclarationOverrides {
                    run_time_frames: Some(19),
                    ..DeclarationOverrides::default()
                },
                30,
                MAX_BYTES,
            )
            .unwrap()
            .unwrap();
            assert_eq!(override_declaration.1, 19);
            assert_ne!(override_declaration.0, declaration.0);
            for (swap, path_arc) in [(true, 0.75), (false, 0.25)] {
                let (changed_stage, changed) = future_succession(swap, nested, path_arc);
                assert_eq!(changed_stage.snapshot().to_bytes().unwrap(), before);
                let changed = fresh_declaration(
                    &changed_stage,
                    &changed,
                    DeclarationOverrides::default(),
                    30,
                    MAX_BYTES,
                )
                .unwrap()
                .unwrap();
                assert_eq!(changed.1, 12);
                assert_ne!(
                    changed.0, declaration.0,
                    "the authored future plan is bound"
                );
            }
            assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
            assert!(!native_preparation_supported(animations[0].as_ref()));
            assert!(clone_for_native_preparation(animations[0].as_ref()).is_none());
            assert!(!native_play_supported(&animations));
        }
    }

    #[test]
    fn future_successions_refuse_initialized_and_finished_lifecycles() {
        for nested in [false, true] {
            for phase in 0..3 {
                let (mut stage, mut animations) = future_succession(false, nested, 0.75);
                if phase == 0 {
                    animations[0].prepare_timing(30).unwrap();
                } else {
                    let clock = RationalFrameClock::new(30).unwrap();
                    let open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
                    assert!(
                        capture(&stage, &clock, &animations, &open, MAX_BYTES)
                            .unwrap()
                            .is_some(),
                        "active native lifecycles use the separate durable continuation capability"
                    );
                    if phase == 2 {
                        crate::finish_open_play(&mut stage, &mut animations, open).unwrap();
                    }
                }
                let before = stage.snapshot().to_bytes().unwrap();
                assert!(
                    fresh_declaration(
                        &stage,
                        &animations,
                        DeclarationOverrides::default(),
                        30,
                        MAX_BYTES,
                    )
                    .unwrap()
                    .is_none(),
                    "phase={phase}, nested={nested}"
                );
                assert!(
                    declaration_bytes(
                        &stage,
                        &animations,
                        DeclarationOverrides::default(),
                        MAX_BYTES,
                    )
                    .unwrap()
                    .is_none()
                );
                assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
            }
        }
    }

    #[test]
    fn future_matching_declarations_bind_the_original_plan_during_an_earlier_reveal() {
        let mut stage = Stage::new();
        let source = stage.add(Mobject::vector_from_points(&[
            [0.0, 0.0, 0.0],
            [0.5, 1.0, 0.0],
            [1.0, 0.0, 0.0],
        ]));
        let target = stage.copy_family(source).unwrap();
        stage.shift(target, [2.0, 0.0, 0.0]);
        let animations: Vec<Box<dyn Animation>> = vec![Box::new(
            TransformMatchingParts::new(&mut stage, source, target).unwrap(),
        )];
        let before = stage.snapshot();
        let original = fresh_declaration(
            &stage,
            &animations,
            DeclarationOverrides::default(),
            30,
            MAX_BYTES,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            Reader::open(
                &original.0,
                DECLARATION_SCHEMA,
                limits(MAX_BYTES),
                UnknownPolicy::Strict,
            )
            .unwrap()
            .version(),
            (1, 6)
        );
        assert!(!native_preparation_supported(animations[0].as_ref()));
        stage.get_mut(source).unwrap().buffer.resize(0).unwrap();
        let during_reveal = stage.snapshot().to_bytes().unwrap();
        assert_eq!(
            fresh_declaration(
                &stage,
                &animations,
                DeclarationOverrides::default(),
                30,
                MAX_BYTES,
            )
            .unwrap()
            .unwrap(),
            original,
            "a preceding reveal must not rewrite a future matching declaration"
        );
        assert_eq!(stage.snapshot().to_bytes().unwrap(), during_reveal);
        stage.restore(&before);
        stage.delete(source).unwrap();
        assert!(
            fresh_declaration(
                &stage,
                &animations,
                DeclarationOverrides::default(),
                30,
                MAX_BYTES,
            )
            .unwrap()
            .is_none(),
            "a missing authored identity cannot be rebound to a different object"
        );
    }

    #[test]
    fn future_composition_declarations_keep_rate_depth_and_document_limits() {
        fn opaque_rate(_: f64) -> f64 {
            panic!("declaring a future composition must not evaluate its rate")
        }

        let (stage, mut animations) = future_succession(false, false, 0.75);
        let before = stage.snapshot().to_bytes().unwrap();
        assert!(
            fresh_declaration(
                &stage,
                &animations,
                DeclarationOverrides::default(),
                30,
                128,
            )
            .is_err()
        );
        animations[0].state_mut().config.rate_func = RateFunc::Base(opaque_rate);
        assert!(
            fresh_declaration(
                &stage,
                &animations,
                DeclarationOverrides::default(),
                30,
                MAX_BYTES,
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(stage.snapshot().to_bytes().unwrap(), before);

        let (mut stage, mut animations) = future_succession(false, false, 0.75);
        let mut animation = animations.pop().unwrap();
        for _ in 0..MAX_NATIVE_DEPTH {
            animation = Box::new(AnimationGroup::new(&mut stage, vec![animation]).unwrap());
        }
        let before = stage.snapshot().to_bytes().unwrap();
        assert!(
            fresh_declaration(
                &stage,
                &[animation],
                DeclarationOverrides::default(),
                30,
                MAX_BYTES,
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
    }

    #[test]
    fn motion_declarations_bind_captured_points_and_crossfade_controls() {
        let (mut stage, root) = indication_family();
        let target = stage.copy_family(root).unwrap();
        stage.shift(target, [2.0, -1.0, 0.0]);
        let first =
            PathObservation::from_world_points(vec![[1.000_000_000_001, -0.0, 0.0]]).unwrap();
        let changed =
            PathObservation::from_world_points(vec![[1.000_000_000_002, -0.0, 0.0]]).unwrap();
        let fade = crate::fade_transform(&mut stage, root, target).unwrap();
        let variants: Vec<Box<dyn Animation>> = vec![
            Box::new(MoveAlongPath::from_observation(root, first)),
            Box::new(MoveAlongPath::from_observation(root, changed)),
            Box::new(fade.clone()),
            Box::new(fade.clone().with_stretch(false)),
            Box::new(fade.with_dim_to_match(2)),
        ];
        let before = stage.snapshot().to_bytes().unwrap();
        let mut declarations = Vec::new();
        for animation in variants {
            let (bytes, frames) = fresh_declaration(
                &stage,
                &[animation],
                DeclarationOverrides::default(),
                30,
                MAX_BYTES,
            )
            .unwrap()
            .unwrap();
            assert_eq!(frames, 30);
            let reader = Reader::open(
                &bytes,
                DECLARATION_SCHEMA,
                limits(MAX_BYTES),
                UnknownPolicy::Strict,
            )
            .unwrap();
            assert_eq!(reader.version(), (1, 4));
            assert!(!declarations.contains(&bytes));
            declarations.push(bytes);
            assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
        }
        let live = declaration_bytes(
            &stage,
            &[Box::new(MoveAlongPath::new(root, target))],
            DeclarationOverrides::default(),
            MAX_BYTES,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            Reader::open(
                &live,
                DECLARATION_SCHEMA,
                limits(MAX_BYTES),
                UnknownPolicy::Strict
            )
            .unwrap()
            .version(),
            (1, 8)
        );
        assert!(!declarations.contains(&live));
        assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
    }

    #[test]
    fn captured_motion_decode_enforces_geometry_version_and_memory_bounds() {
        let (mut stage, mut animations) = motion_scene(0, false, false);
        let clock = RationalFrameClock::new(30).unwrap();
        let _open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
        let before = stage.snapshot().to_bytes().unwrap();
        for case in 0..7 {
            let schema = if case == 0 {
                Schema::new(*b"FMPC", 1, 1, 3)
            } else {
                SCHEMA
            };
            let mut writer = Writer::with_limits(schema, limits(MAX_BYTES));
            if case < 2 {
                put_native(&mut writer, &stage, animations[0].as_ref(), true).unwrap();
            } else {
                writer.put_u8(10);
                put_state(&mut writer, &stage, animations[0].state(), true).unwrap();
                match case {
                    2 => {
                        writer.put_u32(0);
                    }
                    3 => {
                        writer.put_u32(2);
                        put_vec(&mut writer, [0.0; 3]);
                        put_vec(&mut writer, [1.0; 3]);
                    }
                    4 => {
                        writer.put_u32(u32::MAX);
                    }
                    5 => {
                        writer.put_u32(3);
                        for point in [[0.0; 3], [f64::NAN, 0.0, 0.0], [1.0; 3]] {
                            put_vec(&mut writer, point);
                        }
                    }
                    _ => {
                        writer.put_u32(3);
                        for point in [
                            [-f64::MAX, 0.0, 0.0],
                            [0.0, f64::MAX, 0.0],
                            [f64::MAX, 0.0, 0.0],
                        ] {
                            put_vec(&mut writer, point);
                        }
                    }
                }
            }
            let bytes = writer.finish().unwrap();
            let mut reader =
                Reader::open(&bytes, SCHEMA, limits(MAX_BYTES), UnknownPolicy::Strict).unwrap();
            let mut budget = Budget {
                remaining: if case == 1 { 16 } else { MAX_BYTES },
                native_items: 0,
            };
            assert!(
                get_native(&mut reader, &stage, &mut budget, 30).is_err(),
                "case={case}"
            );
            assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
        }
    }

    #[test]
    fn crossfade_decode_binds_saved_source_and_refuses_invalid_lifecycle() {
        let (mut stage, root) = indication_family();
        let target = stage.copy_family(root).unwrap();
        stage.shift(target, [3.0, -1.0, 0.0]);
        let mut animation = crate::fade_transform_pieces(&mut stage, root, target).unwrap();
        animation.prepare_timing(30).unwrap();
        animation.begin(&mut stage).unwrap();
        animation.interpolate(&mut stage, 0.4);
        assert!(decode_prepared(&stage, &animation).unwrap());
        let before = stage.snapshot().to_bytes().unwrap();
        let mut foreign_stage = Stage::new();
        let foreign = foreign_stage.add(Mobject::new());
        for case in 0..4 {
            let mut forged = animation.clone();
            match case {
                0 => forged.dim_to_match = 3,
                1 => forged.ending = Some(target),
                2 => forged.to_add_on_completion = foreign,
                _ => forged.ending = None,
            }
            assert!(
                !matches!(decode_prepared(&stage, &forged), Ok(true)),
                "case={case}"
            );
            assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
        }
        let mut writer = Writer::with_limits(SCHEMA, limits(MAX_BYTES));
        put_native(&mut writer, &stage, &animation, true).unwrap();
        let bytes = writer.finish().unwrap();
        let saved = stage.saved_state(root).unwrap();
        let different = stage.copy_family(root).unwrap();
        stage.link_saved_state(root, different).unwrap();
        let before = stage.snapshot().to_bytes().unwrap();
        let mut reader =
            Reader::open(&bytes, SCHEMA, limits(MAX_BYTES), UnknownPolicy::Strict).unwrap();
        let mut budget = Budget {
            remaining: MAX_BYTES,
            native_items: 0,
        };
        assert!(get_native(&mut reader, &stage, &mut budget, 30).is_err());
        assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
        stage.link_saved_state(root, saved).unwrap();
    }

    #[test]
    fn reveal_continuation_rejects_forged_hidden_inventory_and_family_links() {
        let (mut stage, root) = indication_family();
        let mut animation = crate::show_increasing_subsets(&stage, root).unwrap();
        animation.state.config.suspend_mobject_updating = true;
        animation.prepare_timing(30).unwrap();
        animation.begin(&mut stage).unwrap();
        assert!(stage.get(root).unwrap().submobjects().is_empty());
        assert!(decode_prepared(&stage, &animation).unwrap());
        let before = stage.snapshot().to_bytes().unwrap();
        for case in 0..5 {
            let mut forged = animation.clone();
            match case {
                0 => forged.all_submobs.swap(0, 1),
                1 => forged.all_submobs[1] = forged.all_submobs[0],
                2 => {
                    forged.all_submobs.pop();
                }
                3 => forged.all_submobs[0] = root,
                _ => {
                    let mut rows = forged.state.families().to_vec();
                    rows[1][0] = rows[2][0];
                    forged.state.families = Arc::from(rows);
                }
            }
            assert!(!decode_prepared(&stage, &forged).unwrap(), "case={case}");
            assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
        }
        let hidden = animation.all_submobs[2];
        stage.set_animating_status(hidden, false, false);
        assert!(!decode_prepared(&stage, &animation).unwrap());
        stage.set_animating_status(hidden, true, false);
        let grandchild = stage.get(hidden).unwrap().submobjects()[0];
        stage.detach(hidden, grandchild);
        assert!(!decode_prepared(&stage, &animation).unwrap());
    }

    #[test]
    fn passing_flash_continuation_binds_exact_profiles_to_the_prepared_geometry() {
        let (mut stage, root) = indication_family();
        let mut animation = VShowPassingFlash::new(root)
            .with_time_width(0.7)
            .with_taper_width(0.2);
        animation.prepare_timing(30).unwrap();
        animation.begin(&mut stage).unwrap();
        animation.interpolate(&mut stage, 0.4);
        assert!(decode_prepared(&stage, &animation).unwrap());
        let before = stage.snapshot().to_bytes().unwrap();
        for case in 0..5 {
            let mut forged = animation.clone();
            match case {
                0 => forged.widths[1].0 = root,
                1 => forged.widths[1].1[1] += 0.125,
                2 => {
                    forged.widths.pop();
                }
                3 => forged.widths[1].1.push(1.0),
                _ => forged.widths.swap(0, 1),
            }
            assert!(!decode_prepared(&stage, &forged).unwrap(), "case={case}");
            assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
        }
        let mut nonfinite = animation.clone();
        nonfinite.widths[1].1[1] = f64::NAN;
        assert!(decode_prepared(&stage, &nonfinite).is_err());
        for time_width in [0.0, -0.5, f64::INFINITY] {
            assert!(
                decode_prepared(&stage, &animation.clone().with_time_width(time_width)).is_err()
            );
        }
    }

    #[test]
    fn new_carrier_declarations_bind_parameters_without_preparing_the_scene() {
        let (stage, root) = indication_family();
        let before = stage.snapshot().to_bytes().unwrap();
        for kind in 0..3 {
            let first: Box<dyn Animation> = match kind {
                0 => Box::new(crate::show_increasing_subsets(&stage, root).unwrap()),
                1 => Box::new(WiggleOutThenIn::new(root)),
                _ => Box::new(VShowPassingFlash::new(root)),
            };
            let changed: Box<dyn Animation> = match kind {
                0 => Box::new(crate::show_submobjects_one_by_one(&stage, root).unwrap()),
                1 => Box::new(WiggleOutThenIn::new(root).with_rotate_about_point([1.0, 2.0, 3.0])),
                _ => Box::new(VShowPassingFlash::new(root).with_taper_width(0.2)),
            };
            let overrides = DeclarationOverrides {
                run_time_frames: Some(7),
                ..DeclarationOverrides::default()
            };
            let (first, frames) = fresh_declaration(&stage, &[first], overrides, 30, MAX_BYTES)
                .unwrap()
                .unwrap();
            let (changed, changed_frames) =
                fresh_declaration(&stage, &[changed], overrides, 30, MAX_BYTES)
                    .unwrap()
                    .unwrap();
            assert_eq!((frames, changed_frames), (7, 7));
            assert_ne!(first, changed, "kind={kind}");
            assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
        }
        for nonfinite in [f64::NAN, f64::INFINITY] {
            let animation: Box<dyn Animation> =
                Box::new(WiggleOutThenIn::new(root).with_n_wiggles(nonfinite));
            assert!(
                declaration_bytes(
                    &stage,
                    &[animation],
                    DeclarationOverrides::default(),
                    MAX_BYTES
                )
                .is_err()
            );
        }
        let mut stale = VShowPassingFlash::new(root);
        stale.widths.push((root, Vec::new()));
        assert!(
            fresh_declaration(
                &stage,
                &[Box::new(stale)],
                DeclarationOverrides::default(),
                30,
                MAX_BYTES
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn new_carrier_decode_enforces_version_counts_and_allocation_limits() {
        let (mut stage, root) = indication_family();
        let mut reveal = crate::show_increasing_subsets(&stage, root).unwrap();
        reveal.prepare_timing(30).unwrap();
        reveal.begin(&mut stage).unwrap();
        let before = stage.snapshot().to_bytes().unwrap();
        for case in 0..4 {
            let schema = if case == 0 {
                Schema::new(*b"FMPC", 1, 1, 2)
            } else {
                SCHEMA
            };
            let mut writer = Writer::with_limits(schema, limits(MAX_BYTES));
            if case < 2 {
                put_native(&mut writer, &stage, &reveal, true).unwrap();
            } else {
                writer.put_u8(if case == 2 { 7 } else { 9 });
                put_state(&mut writer, &stage, &reveal.state, true).unwrap();
                if case == 3 {
                    put_float(&mut writer, 0.3);
                    put_float(&mut writer, 0.05);
                }
                writer.put_u32(u32::MAX);
            }
            let bytes = writer.finish().unwrap();
            let mut reader =
                Reader::open(&bytes, SCHEMA, limits(MAX_BYTES), UnknownPolicy::Strict).unwrap();
            let mut budget = Budget {
                remaining: if case == 1 { 16 } else { MAX_BYTES },
                native_items: 0,
            };
            assert!(
                get_native(&mut reader, &stage, &mut budget, 30).is_err(),
                "case={case}"
            );
        }
        assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
    }

    #[test]
    fn legacy_only_trees_keep_declaration_and_checkpoint_bytes_stable() {
        for nested in [false, true] {
            for new_carrier in [false, true] {
                let (mut stage, root) = indication_family();
                let mut animation: Box<dyn Animation> = if new_carrier {
                    Box::new(WiggleOutThenIn::new(root))
                } else {
                    Box::new(Rotating::new(root))
                };
                if nested {
                    animation = Box::new(AnimationGroup::new(&mut stage, vec![animation]).unwrap());
                    animation = Box::new(AnimationGroup::new(&mut stage, vec![animation]).unwrap());
                }
                let mut animations = vec![animation];
                let declaration = declaration_bytes(
                    &stage,
                    &animations,
                    DeclarationOverrides::default(),
                    MAX_BYTES,
                )
                .unwrap()
                .unwrap();
                let expected_minor = if new_carrier { 3 } else { 2 };
                let reader = Reader::open(
                    &declaration,
                    DECLARATION_SCHEMA,
                    limits(MAX_BYTES),
                    UnknownPolicy::Strict,
                )
                .unwrap();
                assert_eq!(reader.version(), (1, expected_minor));
                if !new_carrier {
                    let legacy = Schema::new(*b"FMPC", 2, 1, 2);
                    let mut writer = Writer::with_limits(legacy, limits(MAX_BYTES));
                    writer.put_u32(1);
                    put_native(&mut writer, &stage, animations[0].as_ref(), false).unwrap();
                    assert_eq!(declaration, writer.finish().unwrap());
                }

                let clock = RationalFrameClock::new(30).unwrap();
                let open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
                let checkpoint = capture(&stage, &clock, &animations, &open, MAX_BYTES)
                    .unwrap()
                    .unwrap();
                let reader = Reader::open(
                    &checkpoint,
                    SCHEMA,
                    limits(MAX_BYTES),
                    UnknownPolicy::Strict,
                )
                .unwrap();
                assert_eq!(reader.version(), (1, expected_minor));
                if !new_carrier {
                    let legacy = Schema::new(*b"FMPC", 1, 1, 2);
                    let mut writer = Writer::with_limits(legacy, limits(MAX_BYTES));
                    writer.put_u32(30).put_i64(0).put_i64(0).put_u32(1);
                    put_native(&mut writer, &stage, animations[0].as_ref(), true).unwrap();
                    assert_eq!(checkpoint, writer.finish().unwrap());
                }
            }
        }
    }

    #[test]
    fn older_native_continuation_documents_remain_readable() {
        let mut stage = Stage::new();
        let mob = stage.add(Mobject::vector_from_points(&[
            [0.0, 0.0, 0.0],
            [0.5, 0.0, 0.0],
            [1.0, 0.0, 0.0],
        ]));
        stage.add_to_scene(mob).unwrap();
        let mut animations: Vec<Box<dyn Animation>> = vec![Box::new(crate::v_fade_in(mob))];
        let clock = RationalFrameClock::new(30).unwrap();
        let open = crate::open_play(&mut stage, &clock, &mut animations).unwrap();
        let legacy = Schema::new(*b"FMPC", 1, 1, 0);
        let mut writer = Writer::with_limits(legacy, limits(MAX_BYTES));
        writer.put_u32(30).put_i64(0).put_i64(0).put_u32(1);
        put_native(&mut writer, &stage, animations[0].as_ref(), true).unwrap();
        let bytes = writer.finish().unwrap();
        let (restored, restored_open) = restore(&stage, &clock, &bytes).unwrap();
        let current = capture(&stage, &clock, &animations, &open, MAX_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(
            capture(&stage, &clock, &restored, &restored_open, MAX_BYTES)
                .unwrap()
                .unwrap(),
            current
        );
        assert!(Reader::open(&current, legacy, limits(MAX_BYTES), UnknownPolicy::Strict).is_err());
    }

    fn put_raw_group(
        writer: &mut Writer,
        stage: &Stage,
        state: &AnimState,
        controls: GroupContinuationControls,
        count: u32,
    ) {
        writer.put_u8(6);
        put_state(writer, stage, state, false).unwrap();
        put_float(writer, controls.layout_lag_ratio);
        put_float(writer, controls.duration_scale);
        put_float(writer, controls.timing_run_time);
        writer.put_bool(controls.run_time_override).put_u32(count);
    }

    #[test]
    fn nested_group_decode_enforces_depth_and_allocation_bounds() {
        let (stage, animation) = prepared_border();
        let state = AnimState::new(animation.state.mobject(), AnimConfig::default());
        let controls = GroupContinuationControls {
            layout_lag_ratio: 0.0,
            duration_scale: 1.0,
            timing_run_time: 1.0,
            run_time_override: false,
        };
        let before = stage.snapshot().to_bytes().unwrap();
        for (depth, allowance) in [(MAX_NATIVE_DEPTH + 1, MAX_BYTES), (1, 4096)] {
            let mut writer = Writer::with_limits(SCHEMA, limits(MAX_BYTES));
            for _ in 0..depth {
                put_raw_group(&mut writer, &stage, &state, controls, 1);
            }
            put_native(&mut writer, &stage, &animation, true).unwrap();
            let bytes = writer.finish().unwrap();
            let mut reader =
                Reader::open(&bytes, SCHEMA, limits(MAX_BYTES), UnknownPolicy::Strict).unwrap();
            let mut budget = Budget {
                remaining: allowance,
                native_items: 0,
            };
            assert!(get_native(&mut reader, &stage, &mut budget, 30).is_err());
        }
        assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
    }

    #[test]
    fn group_decode_refuses_nonfinite_controls_inconsistent_timing_and_forged_counts() {
        let mut stage = Stage::new();
        let mut group = AnimationGroup::new(&mut stage, Vec::new())
            .unwrap()
            .with_run_time(0.2);
        group.prepare_timing(30).unwrap();
        group.begin(&mut stage).unwrap();
        for case in 0..5 {
            let mut controls = group.continuation_controls();
            match case {
                0 => controls.layout_lag_ratio = f64::INFINITY,
                1 => controls.duration_scale = f64::NAN,
                2 => controls.duration_scale = -1.0,
                3 => controls.timing_run_time = 0.3,
                _ => {}
            }
            let mut writer = Writer::with_limits(SCHEMA, limits(MAX_BYTES));
            put_raw_group(
                &mut writer,
                &stage,
                group.state(),
                controls,
                if case == 4 { u32::MAX } else { 0 },
            );
            let bytes = writer.finish().unwrap();
            let mut reader =
                Reader::open(&bytes, SCHEMA, limits(MAX_BYTES), UnknownPolicy::Strict).unwrap();
            let mut budget = Budget {
                remaining: MAX_BYTES,
                native_items: 0,
            };
            assert!(get_native(&mut reader, &stage, &mut budget, 30).is_err());
        }
    }

    #[test]
    fn unknown_nested_children_are_refused_without_calling_their_state_hook() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Unknown {
            state: AnimState,
            refuse_hooks: Arc<AtomicBool>,
        }
        impl Animation for Unknown {
            fn state(&self) -> &AnimState {
                assert!(!self.refuse_hooks.load(Ordering::SeqCst));
                &self.state
            }
            fn state_mut(&mut self) -> &mut AnimState {
                panic!("declaration must not invoke a nested mutable state hook")
            }
            fn effect_signature(&self) -> crate::AnimationSignature {
                crate::AnimationSignature::Pure
            }
            fn interpolate_submobject(&mut self, _: &mut Stage, _: &[Mob], _: f64) {
                panic!("declaration must not invoke interpolation")
            }
        }
        for succession in [false, true] {
            let mut stage = Stage::new();
            let mob = stage.add(Mobject::new());
            let refuse_hooks = Arc::new(AtomicBool::new(false));
            let unknown = Unknown {
                state: AnimState::new(mob, AnimConfig::default()),
                refuse_hooks: refuse_hooks.clone(),
            };
            let children: Vec<Box<dyn Animation>> = vec![Box::new(unknown)];
            let composed: Box<dyn Animation> = if succession {
                Box::new(Succession::new(&mut stage, children).unwrap())
            } else {
                Box::new(AnimationGroup::new(&mut stage, children).unwrap())
            };
            let animations = vec![composed];
            refuse_hooks.store(true, Ordering::SeqCst);
            assert!(!temporary_families_supported(&stage, &animations));
            assert!(
                declaration_bytes(
                    &stage,
                    &animations,
                    DeclarationOverrides::default(),
                    MAX_BYTES,
                )
                .unwrap()
                .is_none()
            );
            assert!(
                fresh_declaration(
                    &stage,
                    &animations,
                    DeclarationOverrides::default(),
                    30,
                    MAX_BYTES,
                )
                .unwrap()
                .is_none()
            );
        }
    }
}

#[cfg(test)]
mod temporary_family_tests {
    use super::*;
    use crate::rate_table::RateSampler;
    use fmn_mobject::Mobject;

    fn native_case(case: usize) -> (Stage, Box<dyn Animation>, Mob, Mob) {
        let mut stage = Stage::new();
        let source = stage.add(Mobject::vector_from_points(&[
            [0.0, 0.0, 0.0],
            [0.5, 1.0, 0.0],
            [1.0, 0.0, 0.0],
        ]));
        let target = stage.add(Mobject::vector_from_points(&[
            [2.0, 0.0, 0.0],
            [2.5, -1.0, 0.0],
            [3.0, 0.0, 0.0],
        ]));
        stage.add_to_scene(source).unwrap();
        let animation: Box<dyn Animation> = match case {
            0 => Box::new(Rotating::new(source)),
            1 => Box::new(Transform::new(source, target)),
            2 => Box::new(DrawBorderThenFill::new(source)),
            _ => Box::new(crate::fade_transform(&mut stage, source, target).unwrap()),
        };
        (stage, animation, source, target)
    }

    #[test]
    fn borrowed_native_lifecycles_retain_starting_and_auxiliary_copies() {
        for case in 0..4 {
            let (mut stage, mut animation, source, target) = native_case(case);
            animation.begin(&mut stage).unwrap();
            let copies = animation
                .all_mobjects()
                .into_iter()
                .skip(1)
                .collect::<Vec<_>>();
            assert!(!copies.is_empty());
            animation.finish(&mut stage);
            animation.clean_up_from_scene(&mut stage);
            assert!(copies.iter().all(|&mob| stage.contains(mob)), "case={case}");
            assert!(stage.contains(source));
            assert!(stage.contains(target));
            drop(animation);
            assert!(copies.iter().all(|&mob| stage.contains(mob)), "case={case}");
        }
    }

    #[test]
    fn scoped_native_copies_survive_finish_and_release_at_the_outer_boundary() {
        for case in 0..4 {
            let (mut stage, mut animation, source, target) = native_case(case);
            let scope = stage.begin_temporary_family_scope();
            animation.begin(&mut stage).unwrap();
            let copies = animation
                .all_mobjects()
                .into_iter()
                .skip(1)
                .collect::<Vec<_>>();
            let members = copies
                .iter()
                .flat_map(|&mob| stage.family(mob))
                .collect::<Vec<_>>();
            assert!(!members.is_empty());
            animation.finish(&mut stage);
            animation.clean_up_from_scene(&mut stage);
            assert!(
                members.iter().all(|&mob| stage.contains(mob)),
                "case={case}"
            );
            drop(animation);
            assert_eq!(
                stage.finish_temporary_family_scope(scope).unwrap(),
                members.len()
            );
            assert!(
                members.iter().all(|&mob| !stage.contains(mob)),
                "case={case}"
            );
            assert!(stage.contains(source));
            assert!(stage.contains(target));
        }
    }

    #[test]
    fn temporary_admission_accepts_native_reversing_successions_without_mutation() {
        let (mut stage, first, source, target) = native_case(1);
        let second = Box::new(Transform::new(source, target));
        let sequence = Succession::new(&mut stage, vec![first, second])
            .unwrap()
            .with_rate_func(RateFunc::Catalog(fmn_core::rate::CatalogRate::ThereAndBack));
        let group = AnimationGroup::new(&mut stage, vec![Box::new(sequence)]).unwrap();
        let animations: Vec<Box<dyn Animation>> = vec![Box::new(group)];
        let before = stage.snapshot_bytes().unwrap();
        assert!(temporary_families_supported(&stage, &animations));
        assert_eq!(stage.snapshot_bytes().unwrap(), before);
    }

    #[test]
    fn temporary_admission_refuses_callback_rates_even_in_future_members() {
        fn custom_rate(_: f64) -> f64 {
            panic!("admission must not evaluate an arbitrary rate");
        }

        for preparing in [false, true] {
            let (mut stage, mut animation, _, _) = native_case(1);
            animation.state_mut().config.rate_func = if preparing {
                RateFunc::Preparing(RateSampler::new(8, |_| {
                    panic!("admission must not evaluate a preparing rate");
                }))
                .squish(0.25, 0.75)
            } else {
                RateFunc::Base(custom_rate).squish(0.25, 0.75)
            };
            let sequence = Succession::new(&mut stage, vec![animation]).unwrap();
            let animations: Vec<Box<dyn Animation>> = vec![Box::new(sequence)];
            assert!(!temporary_families_supported(&stage, &animations));
        }
    }

    #[test]
    fn temporary_admission_refuses_suspended_updaters_on_every_input_family() {
        for location in 0..4 {
            for dt in [false, true] {
                let (mut stage, mut animation, source, target) = native_case(1);
                let source_child = stage.add(Mobject::new());
                let target_child = stage.add(Mobject::new());
                stage.attach(source, source_child).unwrap();
                stage.attach(target, target_child).unwrap();
                let bystander = stage.add(Mobject::new());
                let bystander_child = stage.add(Mobject::new());
                stage.attach(bystander, bystander_child).unwrap();
                stage.add_to_scene(bystander).unwrap();
                let updater_owner = match location {
                    0 => source_child,
                    1 => target_child,
                    2 => bystander_child,
                    _ => {
                        animation.begin(&mut stage).unwrap();
                        stage.family(animation.state().starting_mobject().unwrap())[1]
                    }
                };
                let sequence = Succession::new(&mut stage, vec![animation]).unwrap();
                let group = AnimationGroup::new(&mut stage, vec![Box::new(sequence)]).unwrap();
                let animations: Vec<Box<dyn Animation>> = vec![Box::new(group)];
                assert!(temporary_families_supported(&stage, &animations));
                if dt {
                    stage
                        .add_dt_updater(
                            updater_owner,
                            |_, _, _| {
                                panic!("admission must not call updaters");
                            },
                            false,
                        )
                        .unwrap();
                } else {
                    stage
                        .add_updater(
                            updater_owner,
                            |_, _| {
                                panic!("admission must not call updaters");
                            },
                            false,
                        )
                        .unwrap();
                }
                stage.suspend_updating(updater_owner, false);
                assert!(
                    !temporary_families_supported(&stage, &animations),
                    "location={location}, dt={dt}"
                );
            }
        }
    }
}

#[cfg(test)]
mod exact_rate_tests {
    use super::*;
    use crate::rate_table::{ExactRateTable, RateSampler};
    use fmn_mobject::Mobject;

    fn rate_document(rate: &RateFunc, minor: u16) -> Vec<u8> {
        let mut writer = Writer::with_limits(Schema { minor, ..SCHEMA }, limits(MAX_BYTES));
        put_rate(&mut writer, rate).unwrap();
        writer.finish().unwrap()
    }

    fn decode_rate(bytes: &[u8], allowance: usize) -> Result<RateFunc, Error> {
        let mut reader = Reader::open(bytes, SCHEMA, limits(MAX_BYTES), UnknownPolicy::Strict)?;
        let mut budget = Budget {
            remaining: allowance,
            native_items: 0,
        };
        let rate = get_rate(&mut reader, &mut budget, 0)?;
        reader.finish()?;
        Ok(rate)
    }

    fn raw_table(pairs: &[(u64, u64)], minor: u16) -> Vec<u8> {
        let mut writer = Writer::with_limits(Schema { minor, ..SCHEMA }, limits(MAX_BYTES));
        writer.put_u8(4);
        put_count(&mut writer, pairs.len()).unwrap();
        for &(key, value) in pairs {
            writer.put_u64(key).put_u64(value);
        }
        writer.finish().unwrap()
    }

    fn endpoint_rate(negative_zero: bool) -> RateFunc {
        let collector = RateSampler::new(2, move |alpha| {
            Ok(if negative_zero && alpha == 0.0 {
                -0.0
            } else {
                alpha
            })
        });
        collector.eval(0.0);
        collector.eval(1.0);
        collector.finish().unwrap()
    }

    #[test]
    fn exact_wire_preserves_binary64_pairs_and_nested_combinators() {
        let collector = RateSampler::new(8, |alpha| {
            Ok(if alpha == 0.0 { -alpha } else { alpha * 1.5 })
        });
        let inputs = [0.0, -0.0, f64::from_bits(1), -0.125, 0.5, 1.0];
        for alpha in inputs {
            collector.eval(alpha);
        }
        let original = collector.finish().unwrap();
        let bytes = rate_document(&original, 5);
        let restored = decode_rate(&bytes, MAX_BYTES).unwrap();
        for alpha in inputs {
            assert_eq!(
                restored.eval(alpha).to_bits(),
                original.eval(alpha).to_bits()
            );
        }
        assert!(!restored.is_linear());
        assert_eq!(rate_document(&restored, 5), bytes);
        let nested = RateFunc::Scaled {
            inner: Box::new(RateFunc::Squish {
                inner: Box::new(original),
                a: 0.25,
                b: 0.75,
            }),
            proportion: -2.0,
        };
        let bytes = rate_document(&nested, 5);
        let restored = decode_rate(&bytes, MAX_BYTES).unwrap();
        assert_eq!(rate_document(&restored, 5), bytes);
        assert_eq!(rate_minor(&restored), 5);

        let empty = RateSampler::new(0, |_| unreachable!("empty rates do not execute callbacks"))
            .finish()
            .unwrap();
        let restored = decode_rate(&rate_document(&empty, 5), MAX_BYTES).unwrap();
        assert!(matches!(restored, RateFunc::Exact(values) if values.is_empty()));
    }

    #[test]
    fn exact_wire_rejects_ambiguous_keys_nonfinite_data_old_versions_and_budgets() {
        let zero = 0.0_f64.to_bits();
        let one = 1.0_f64.to_bits();
        for pairs in [
            vec![(zero, zero), (zero, one)],
            vec![(one, one), (zero, zero)],
            vec![(f64::NAN.to_bits(), zero)],
            vec![(f64::INFINITY.to_bits(), zero)],
            vec![(zero, f64::NAN.to_bits())],
            vec![(zero, f64::NEG_INFINITY.to_bits())],
        ] {
            assert!(decode_rate(&raw_table(&pairs, 5), MAX_BYTES).is_err());
        }
        let valid = [(zero, (-0.0_f64).to_bits()), (one, one)];
        assert!(decode_rate(&raw_table(&valid, 4), MAX_BYTES).is_err());
        assert!(decode_rate(&raw_table(&valid, 5), std::mem::size_of::<RateFunc>()).is_err());
        let mut writer = Writer::with_limits(SCHEMA, limits(MAX_BYTES));
        writer.put_u8(4).put_u32(u32::MAX);
        assert!(decode_rate(&writer.finish().unwrap(), MAX_BYTES).is_err());
    }

    #[test]
    fn exact_wire_does_not_clear_failures_or_capture_preparing_callbacks() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let failed = endpoint_rate(false);
        let _ = failed.eval(0.5);
        assert!(failed.error().is_some());
        assert!(!rate_supported(&failed, 0));
        let mut writer = Writer::with_limits(SCHEMA, limits(MAX_BYTES));
        assert!(put_rate(&mut writer, &failed).is_err());
        assert!(!rate_supported(&failed.squish(0.5, 0.5), 0));

        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let collector = RateSampler::new(8, move |alpha| {
            observed.fetch_add(1, Ordering::SeqCst);
            Ok(alpha)
        });
        let preparing = RateFunc::Preparing(collector).squish(0.5, 0.5);
        assert!(!rate_supported(&preparing, 0));
        let mut writer = Writer::with_limits(SCHEMA, limits(MAX_BYTES));
        assert!(put_rate(&mut writer, &preparing).is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn declarations_admit_effective_overrides_and_each_groups_own_rate() {
        let mut stage = Stage::new();
        let root = stage.add(Mobject::from_points(&[[1.0, 0.0, 0.0]]));
        let ordinary: Vec<Box<dyn Animation>> = vec![Box::new(Rotating::new(root))];
        let legacy = declaration_bytes(
            &stage,
            &ordinary,
            DeclarationOverrides::default(),
            MAX_BYTES,
        )
        .unwrap()
        .unwrap();
        let rate = endpoint_rate(true);
        let changed = endpoint_rate(false);
        let mut declarations = Vec::new();
        for exact in [&rate, &changed] {
            let bytes = declaration_bytes(
                &stage,
                &ordinary,
                DeclarationOverrides {
                    rate_func: Some(exact),
                    ..DeclarationOverrides::default()
                },
                MAX_BYTES,
            )
            .unwrap()
            .unwrap();
            let reader = Reader::open(
                &bytes,
                DECLARATION_SCHEMA,
                limits(MAX_BYTES),
                UnknownPolicy::Strict,
            )
            .unwrap();
            assert_eq!(reader.version(), (1, 5));
            declarations.push(bytes);
        }
        assert_ne!(
            declarations[0], declarations[1],
            "output signed zero binds identity"
        );
        assert_eq!(
            declaration_bytes(
                &stage,
                &ordinary,
                DeclarationOverrides::default(),
                MAX_BYTES
            )
            .unwrap()
            .unwrap(),
            legacy
        );
        let reader = Reader::open(
            &legacy,
            DECLARATION_SCHEMA,
            limits(MAX_BYTES),
            UnknownPolicy::Strict,
        )
        .unwrap();
        assert_eq!(reader.version(), (1, 2));

        let group = AnimationGroup::new(&mut stage, ordinary)
            .unwrap()
            .with_rate_func(rate);
        let before = stage.snapshot().to_bytes().unwrap();
        let (bytes, _) = fresh_declaration(
            &stage,
            &[Box::new(group)],
            DeclarationOverrides::default(),
            30,
            MAX_BYTES,
        )
        .unwrap()
        .unwrap();
        let reader = Reader::open(
            &bytes,
            DECLARATION_SCHEMA,
            limits(MAX_BYTES),
            UnknownPolicy::Strict,
        )
        .unwrap();
        assert_eq!(reader.version(), (1, 5));
        assert_eq!(stage.snapshot().to_bytes().unwrap(), before);
    }

    #[test]
    fn effective_override_admission_charges_repeated_tables_and_bounds_depth() {
        let mut stage = Stage::new();
        let root = stage.add(Mobject::from_points(&[[1.0, 0.0, 0.0]]));
        let animations: Vec<Box<dyn Animation>> = (0..32)
            .map(|_| Box::new(Rotating::new(root)) as Box<dyn Animation>)
            .collect();
        // One MiB of shared samples needs more than 64 MiB when repeated
        // across the 32 independent wire occurrences and decode temporaries.
        let count = MAX_BYTES / (32 * 2 * std::mem::size_of::<(u64, f64)>());
        let samples: Vec<_> = (0..count)
            .map(|index| ((index as f64).to_bits(), index as f64))
            .collect();
        let rate = RateFunc::Exact(Arc::new(
            ExactRateTable::from_samples(samples.into_boxed_slice()).unwrap(),
        ));
        assert!(capture_budget(&animations).is_ok());
        assert!(
            declaration_bytes(
                &stage,
                &animations,
                DeclarationOverrides {
                    rate_func: Some(&rate),
                    ..DeclarationOverrides::default()
                },
                MAX_BYTES,
            )
            .unwrap()
            .is_none()
        );
        let mut deep = RateFunc::linear();
        for _ in 0..=MAX_RATE_DEPTH {
            deep = deep.squish(0.1, 0.9);
        }
        assert!(
            declaration_bytes(
                &stage,
                &animations,
                DeclarationOverrides {
                    rate_func: Some(&deep),
                    ..DeclarationOverrides::default()
                },
                MAX_BYTES,
            )
            .unwrap()
            .is_none()
        );
    }
}
