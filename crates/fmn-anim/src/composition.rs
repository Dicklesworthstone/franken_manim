//! Composition — the interval algebra (§9.4, fm-hfe).
//!
//! Mirrors `manimlib/animation/composition.py` at the pinned commit
//! (`3b1b/manim @ 6199a00d4c1b1127ebe45cb629c3f22538b10e13`): one interval
//! model, three operators.
//!
//! **The interval model.** [`build_timings`] is the Reference's
//! `build_animations_with_timings`, formula for formula: member *k* occupies
//! `[start_k, start_k + run_time_k]` on the group's internal timeline, and
//! the next member starts at `interpolate(start_k, end_k, lag_ratio)` — so
//! `lag_ratio = 0` stacks every member at zero (simultaneous), `1` lays them
//! end to end (successive), and anything between overlaps them by a fixed
//! fraction of each member's own duration. The group's derived `run_time` is
//! the largest end time; a member's sub-alpha is its window position,
//! clipped to `[0, 1]`, which is what makes a short member hold its end
//! state while a long one finishes.
//!
//! **One normalized-alpha pipeline (§9.4).** A group's own alpha enters the
//! same pipeline every leaf animation uses — [`time_spanned_alpha`] then the
//! rate curve — before it becomes a position on the internal timeline. The
//! group's `lag_ratio` is *not* re-applied as a per-submobject lag: it is
//! already spent in the timings, and applying it twice is the one way to
//! double-count in this design.
//!
//! **Two deliberate divergences (D5, BN-11).**
//!
//! - *The Reference's group ignores its own `rate_func` and `time_span`*
//!   (`AnimationGroup.interpolate` overrides `Animation.interpolate` and
//!   consumes raw alpha), so `AnimationGroup(..., rate_func=there_and_back)`
//!   is silently inert. Here the pipeline runs, and a group's rate curve
//!   defaults to [`RateFunc::linear`] rather than `smooth` so the *default*
//!   composition is bit-for-bit the Reference's: members own their easing;
//!   the group's curve shapes the composition's timeline. Nested groups with
//!   independent rate functions compose exactly as written.
//! - *The Reference's `Succession` ignores its members' run times* — it
//!   picks the active member with `integer_interpolate(0, len, alpha)`, i.e.
//!   equal shares — while deriving its own `run_time` from those very run
//!   times, so `Succession(a(run_time=3), b(run_time=1))` runs 4 seconds and
//!   gives each member 2. And when one frame's alpha step crosses more than
//!   one member, the members in between are never begun or finished, so
//!   their effects vanish. [`Succession`] maps alpha through the same
//!   timings every other operator uses and walks the intermediate members in
//!   order.
//!
//! **What is *not* divergent:** each member still lands on its own
//! `final_alpha_value` at `finish` (a group's own `final_alpha_value` is not
//! a second landing point). That is load-bearing rather than incidental —
//! `FadeOut` finishes at alpha 0 precisely so a removed mobject is left in
//! its original state — and a group that overrode it would break every
//! remover it contains.

use std::any::Any;
use std::collections::HashSet;
use std::sync::Arc;

use fmn_core::constants::{
    DEFAULT_STROKE_WIDTH, DEFAULT_VMOBJECT_FILL_COLOR, DEFAULT_VMOBJECT_STROKE_COLOR,
};
use fmn_mobject::{FamilyCheckpoint, Mob, Mobject, Stage, StageError};

use crate::animation::{
    AnimConfig, AnimError, AnimState, Animation, AnimationSignature, RateFunc, check_updater_error,
    clip, time_spanned_alpha, validate_begin_state,
};
use crate::clock::{ClockError, Duration, FrameDuration, FramePosition};

/// The Reference's `DEFAULT_LAGGED_START_LAG_RATIO`.
pub const DEFAULT_LAGGED_START_LAG_RATIO: f64 = 0.05;

// ---------------------------------------------------------------- intervals

/// One member's window on a composition's internal timeline. Ordinary
/// timing tables use seconds; frame-native sampling projections use frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Interval {
    /// When the member starts.
    pub start: f64,
    /// When the member reaches its own alpha 1.
    pub end: f64,
}

/// A prepared composition's interpolation windows and sampling law.
///
/// Host callback drivers use this projection to share Choreo's frame
/// boundary arithmetic. It is produced after [`Animation::prepare_timing`].
/// Floating-point windows remain available for compatibility and reporting.
/// Exact-position methods retain every fractional boundary for host callbacks.
#[derive(Clone, Debug)]
pub struct CompositionTiming {
    intervals: Vec<Interval>,
    max_end: f64,
    frame_native: bool,
    state: AnimState,
    exact: Option<Arc<ExactTimings>>,
}

impl CompositionTiming {
    /// Member windows in frame units when [`Self::is_frame_native`] is
    /// true, and in seconds otherwise.
    #[must_use]
    pub fn intervals(&self) -> &[Interval] {
        &self.intervals
    }

    /// The largest endpoint, in the same units as [`Self::intervals`].
    #[must_use]
    pub fn max_end(&self) -> f64 {
        self.max_end
    }

    /// Whether the interpolation windows use frame coordinates.
    #[must_use]
    pub fn is_frame_native(&self) -> bool {
        self.frame_native
    }

    /// Whether exact frame positions are available for scheduling. An explicit
    /// frame override over seconds-only members also prepares exact positions,
    /// while retaining the historical seconds-valued float projection above.
    #[must_use]
    pub fn uses_exact_positions(&self) -> bool {
        self.exact.is_some()
    }

    /// Apply the native composition's complete timing pipeline at a
    /// clock frame or a parent's local frame position.
    #[must_use]
    pub fn position_at_frame(&self, frame: f64, fps: u32) -> f64 {
        timeline_frame_position(&self.state, frame, fps, self.max_end)
    }

    pub(crate) fn position_at_alpha(&self, alpha: f64) -> f64 {
        timeline_position(&self.state.config, alpha, self.max_end)
    }

    pub(crate) fn exact_position_at_alpha(
        &self,
        alpha: f64,
    ) -> Result<(FramePosition, u32), AnimError> {
        exact_position_from_alpha(&self.state, alpha, self.exact_timings()?)
    }

    pub(crate) fn clamp_position(
        &self,
        position: &FramePosition,
    ) -> Result<FramePosition, AnimError> {
        self.exact_timings()?.clamp_position(position)
    }

    /// The exact native rate-function input at a frame position. A host
    /// providing its own callable evaluates it at this alpha and multiplies
    /// the result by [`Self::max_end`]. An identity rate with no time span
    /// should use [`Self::position_at_frame`] to retain integer boundaries.
    #[must_use]
    pub fn rate_alpha_at_frame(&self, frame: f64, fps: u32) -> f64 {
        time_spanned_alpha(
            self.state.frame_alpha(frame, fps),
            self.state.config.run_time,
            self.state.config.time_span,
        )
    }

    fn exact_timings(&self) -> Result<&ExactTimings, AnimError> {
        self.exact.as_deref().ok_or(AnimError::InvalidFramePhase(
            "composition has no prepared exact frame coordinates",
        ))
    }

    /// Map an exact local clock position through the group's time span and
    /// native rate function. Requires [`Self::uses_exact_positions`].
    pub fn position_at_position(
        &self,
        position: &FramePosition,
        fps: u32,
    ) -> Result<FramePosition, AnimError> {
        self.exact_timings()?.position(&self.state, position, fps)
    }

    /// The input for an external rate callback. Exact linear callbacks can
    /// use [`Self::position_at_position`] directly; arbitrary callbacks consume
    /// this f64 and return their output to [`Self::position_from_rate_alpha`].
    pub fn rate_alpha_at_position(
        &self,
        position: &FramePosition,
        fps: u32,
    ) -> Result<f64, AnimError> {
        self.exact_timings()?
            .progress(&self.state, position, fps)?
            .interpolation_alpha()
            .map_err(AnimError::Clock)
    }

    /// Lift the exact binary value returned by a host rate callback and scale
    /// it by the unrounded internal extent. Negative outputs remain signed.
    pub fn position_from_rate_alpha(&self, alpha: f64) -> Result<FramePosition, AnimError> {
        self.exact_timings()?.position_from_rate_alpha(alpha)
    }

    /// The last member whose exact start has been reached. Empty groups have
    /// no member; a negative position selects the first nonempty group member.
    pub fn member_at_position(&self, position: &FramePosition) -> Result<Option<usize>, AnimError> {
        self.exact_timings()?.member_at(position)
    }

    /// A child's clipped interpolation alpha, with exact endpoint decisions.
    pub fn sub_alpha_at_position(
        &self,
        index: usize,
        position: &FramePosition,
    ) -> Result<f64, AnimError> {
        self.exact_timings()?.sub_alpha(index, position)
    }

    /// A child's exact local frame position strictly inside its window.
    /// Endpoints use the corresponding zero/one alpha; zero-duration windows
    /// retain their established zero-alpha behavior.
    pub fn interior_frame_at_position(
        &self,
        index: usize,
        position: &FramePosition,
    ) -> Result<Option<FramePosition>, AnimError> {
        self.exact_timings()?.interior_frame(index, position)
    }
}

#[derive(Clone, Debug)]
struct ExactInterval {
    start: FramePosition,
    end: FramePosition,
}

/// Prepared once and shared by serial, frozen and host-callback dispatch.
#[derive(Clone, Debug)]
pub(crate) struct ExactTimings {
    intervals: Vec<ExactInterval>,
    max_end: FramePosition,
    fps: u32,
}

impl ExactTimings {
    fn interval(&self, index: usize) -> Result<&ExactInterval, AnimError> {
        self.intervals
            .get(index)
            .ok_or(AnimError::InvalidFramePhase(
                "composition member is outside its prepared exact timing table",
            ))
    }

    fn progress(
        &self,
        state: &AnimState,
        position: &FramePosition,
        fps: u32,
    ) -> Result<FramePosition, AnimError> {
        if fps != self.fps {
            return Err(AnimError::Clock(crate::ClockError::FrameRateMismatch));
        }
        if let Some((start, end)) = state.config.time_span {
            if end <= start {
                return Err(AnimError::InvalidTimeSpan { start, end });
            }
            let scale = FramePosition::from_frame(i64::from(fps));
            let start = FramePosition::from_f64(start)
                .and_then(|start| start.checked_multiply(&scale))
                .map_err(AnimError::Clock)?;
            let end = FramePosition::from_f64(end)
                .and_then(|end| end.checked_multiply(&scale))
                .map_err(AnimError::Clock)?;
            return position
                .checked_subtract(&start)
                .and_then(|local| local.checked_divide(&end.checked_subtract(&start)?))
                .and_then(|alpha| alpha.clamp_unit())
                .map_err(AnimError::Clock);
        }
        let duration = state
            .prepared_duration()
            .ok_or(AnimError::InvalidFramePhase(
                "exact composition was not bound to a frame grid",
            ))?;
        if duration.fps() != fps {
            return Err(AnimError::Clock(crate::ClockError::FrameRateMismatch));
        }
        let duration = duration.as_position();
        if duration
            .checked_cmp(&FramePosition::from_frame(0))
            .map_err(AnimError::Clock)?
            .is_eq()
        {
            return Ok(FramePosition::from_frame(0));
        }
        position.checked_divide(&duration).map_err(AnimError::Clock)
    }

    pub(crate) fn position(
        &self,
        state: &AnimState,
        position: &FramePosition,
        fps: u32,
    ) -> Result<FramePosition, AnimError> {
        if state.config.time_span.is_none() && state.config.rate_func.is_linear() {
            let duration = state
                .prepared_duration()
                .ok_or(AnimError::InvalidFramePhase(
                    "exact composition was not bound to a frame grid",
                ))?;
            if fps != self.fps || duration.fps() != fps {
                return Err(AnimError::Clock(crate::ClockError::FrameRateMismatch));
            }
            let extent = duration.as_position();
            if extent
                .checked_cmp(&self.max_end)
                .map_err(AnimError::Clock)?
                .is_eq()
            {
                // An unscaled group is the identity even when its parent
                // supplies a fractional position. Avoid growing redundant
                // numerator/denominator factors at every nested level.
                return Ok(
                    if extent
                        .checked_cmp(&FramePosition::from_frame(0))
                        .map_err(AnimError::Clock)?
                        .is_eq()
                    {
                        FramePosition::from_frame(0)
                    } else {
                        position.clone()
                    },
                );
            }
        }
        let progress = self.progress(state, position, fps)?;
        if state.config.rate_func.is_linear() {
            progress
                .checked_multiply(&self.max_end)
                .map_err(AnimError::Clock)
        } else {
            let alpha = progress.interpolation_alpha().map_err(AnimError::Clock)?;
            self.position_from_rate_alpha(state.config.rate_func.eval(alpha))
        }
    }

    fn position_from_rate_alpha(&self, alpha: f64) -> Result<FramePosition, AnimError> {
        FramePosition::from_f64(alpha)
            .and_then(|alpha| alpha.checked_multiply(&self.max_end))
            .map_err(AnimError::Clock)
    }

    fn clamp_position(&self, position: &FramePosition) -> Result<FramePosition, AnimError> {
        let zero = FramePosition::from_frame(0);
        if position
            .checked_cmp(&zero)
            .map_err(AnimError::Clock)?
            .is_lt()
        {
            Ok(zero)
        } else if position
            .checked_cmp(&self.max_end)
            .map_err(AnimError::Clock)?
            .is_gt()
        {
            Ok(self.max_end.clone())
        } else {
            Ok(position.clone())
        }
    }

    fn member_at(&self, position: &FramePosition) -> Result<Option<usize>, AnimError> {
        let mut active = (!self.intervals.is_empty()).then_some(0);
        for (index, interval) in self.intervals.iter().enumerate() {
            if !position
                .checked_cmp(&interval.start)
                .map_err(AnimError::Clock)?
                .is_lt()
            {
                active = Some(index);
            }
        }
        Ok(active)
    }

    pub(crate) fn sub_alpha(
        &self,
        index: usize,
        position: &FramePosition,
    ) -> Result<f64, AnimError> {
        let interval = self.interval(index)?;
        if interval
            .end
            .checked_cmp(&interval.start)
            .map_err(AnimError::Clock)?
            .is_eq()
            || !position
                .checked_cmp(&interval.start)
                .map_err(AnimError::Clock)?
                .is_gt()
        {
            return Ok(0.0);
        }
        if !position
            .checked_cmp(&interval.end)
            .map_err(AnimError::Clock)?
            .is_lt()
        {
            return Ok(1.0);
        }
        position
            .checked_subtract(&interval.start)
            .and_then(|local| {
                local.checked_divide(&interval.end.checked_subtract(&interval.start)?)
            })
            .and_then(|alpha| alpha.interpolation_alpha())
            .map_err(AnimError::Clock)
    }

    pub(crate) fn interior_frame(
        &self,
        index: usize,
        position: &FramePosition,
    ) -> Result<Option<FramePosition>, AnimError> {
        let interval = self.interval(index)?;
        if position
            .checked_cmp(&interval.start)
            .map_err(AnimError::Clock)?
            .is_gt()
            && position
                .checked_cmp(&interval.end)
                .map_err(AnimError::Clock)?
                .is_lt()
        {
            Ok(Some(
                position
                    .checked_subtract(&interval.start)
                    .map_err(AnimError::Clock)?,
            ))
        } else {
            Ok(None)
        }
    }
}

impl Interval {
    /// The window's duration (`end - start`).
    #[must_use]
    pub fn duration(&self) -> f64 {
        self.end - self.start
    }

    /// Where `time` sits inside the window, clipped to `[0, 1]` — the
    /// Reference's `clip((time - start_time) / anim_time, 0, 1)`, with the
    /// same `anim_time == 0 ⇒ 0` degenerate branch.
    #[must_use]
    pub fn sub_alpha(&self, time: f64) -> f64 {
        let duration = self.duration();
        if duration == 0.0 {
            0.0
        } else {
            clip((time - self.start) / duration, 0.0, 1.0)
        }
    }

    pub(crate) fn interior_frame(&self, time: f64) -> Option<f64> {
        (time > self.start && time < self.end).then_some(time - self.start)
    }
}

/// The Reference's `build_animations_with_timings`: lay `run_times` out at
/// `lag_ratio`, each member starting where `interpolate(start, end,
/// lag_ratio)` puts it.
#[must_use]
pub fn build_timings(run_times: &[f64], lag_ratio: f64) -> Vec<Interval> {
    let mut out = Vec::with_capacity(run_times.len());
    let mut curr_time = 0.0;
    for &run_time in run_times {
        let start = curr_time;
        let end = start + run_time;
        out.push(Interval { start, end });
        // The Reference's `interpolate(start_time, end_time, lag_ratio)`.
        // Preserve its operation order: reassociation can add one frame
        // when max_end_time reaches the rational clock (fm-7l9k).
        curr_time = (1.0 - lag_ratio) * start + lag_ratio * end;
    }
    out
}

/// The largest end time in a timing table (the Reference's `max_end_time`,
/// `default=0`).
fn max_end_time(timings: &[Interval]) -> f64 {
    timings.iter().map(|i| i.end).fold(0.0, f64::max)
}

struct ResolvedTimings {
    seconds: Vec<Interval>,
    frames: Option<Vec<Interval>>,
    duration: FrameDuration,
    exact: Option<Arc<ExactTimings>>,
}

/// Preserve the Reference's float operation order for an all-seconds
/// composition. A composition containing an exact-frame member instead
/// builds its entire interval algebra in exact frame units, with one
/// ceiling after the longest endpoint has been selected.
fn resolve_timings(
    animations: &[Box<dyn Animation>],
    lag_ratio: f64,
    fps: u32,
    force_frames: bool,
) -> Result<ResolvedTimings, AnimError> {
    let durations = animations
        .iter()
        .map(|animation| animation.duration_on_grid(fps))
        .collect::<Result<Vec<_>, _>>()?;
    let frame_native_members = durations.iter().any(FrameDuration::is_frame_native);
    if !force_frames && !frame_native_members {
        let seconds = build_timings(
            &durations
                .iter()
                .map(FrameDuration::to_seconds)
                .collect::<Vec<_>>(),
            lag_ratio,
        );
        let duration = FrameDuration::new(max_end_time(&seconds), fps).map_err(AnimError::Clock)?;
        return Ok(ResolvedTimings {
            seconds,
            frames: None,
            duration,
            exact: None,
        });
    }
    let mut start = FrameDuration::new(Duration::Frames(0), fps).map_err(AnimError::Clock)?;
    let legacy_seconds = (!frame_native_members).then(|| {
        build_timings(
            &durations
                .iter()
                .map(FrameDuration::to_seconds)
                .collect::<Vec<_>>(),
            lag_ratio,
        )
    });
    let mut duration = start.clone();
    let mut seconds = Vec::with_capacity(durations.len());
    let mut frames = Vec::with_capacity(durations.len());
    let mut exact = Vec::with_capacity(durations.len());
    for member in durations {
        let end = start.checked_add(&member).map_err(AnimError::Clock)?;
        if end.cmp_duration(&duration).is_gt() {
            duration = end.clone();
        }
        seconds.push(Interval {
            start: start.to_seconds(),
            end: end.to_seconds(),
        });
        frames.push(Interval {
            start: start.frame_units(),
            end: end.frame_units(),
        });
        exact.push(ExactInterval {
            start: start.as_position(),
            end: end.as_position(),
        });
        start = start
            .checked_add(&member.checked_scale(lag_ratio).map_err(AnimError::Clock)?)
            .map_err(AnimError::Clock)?;
    }
    // Internal windows are interpolation coordinates, not clock segments.
    // A parent override or duration scale may compress them into a valid
    // segment, so enforce the i64 limit only when the final clock is planned.
    // Native members retain the established finite frame-projection bound.
    // Explicit frame overrides over seconds-only members retain their legacy
    // seconds projection; their new exact positions need no float conversion.
    if frame_native_members && !duration.frame_units().is_finite() {
        return Err(AnimError::Clock(ClockError::NonFiniteRunTime));
    }
    Ok(ResolvedTimings {
        seconds: legacy_seconds.unwrap_or(seconds),
        frames: frame_native_members.then_some(frames),
        exact: Some(Arc::new(ExactTimings {
            intervals: exact,
            max_end: duration.as_position(),
            fps,
        })),
        duration,
    })
}

fn group_duration(
    config: &AnimConfig,
    derived: FrameDuration,
    explicit_seconds: bool,
    duration_scale: f64,
    fps: u32,
) -> Result<FrameDuration, AnimError> {
    if config.run_time_frames.is_some() || explicit_seconds {
        let duration = config.duration_on_grid(fps)?;
        // A seconds override changes the group's extent, not the native
        // timing of its descendants. Keep that provenance so an enclosing
        // composition still passes frame positions through this group.
        return Ok(if derived.is_frame_native() {
            duration.into_frame_native()
        } else {
            duration
        });
    }
    let derived = if duration_scale == 1.0 {
        derived
    } else {
        if !duration_scale.is_finite() || duration_scale < 0.0 {
            return Err(AnimError::Clock(ClockError::InvalidFrameLag));
        }
        if derived.is_frame_native() {
            derived
                .checked_scale(duration_scale)
                .map_err(AnimError::Clock)?
        } else {
            FrameDuration::new(derived.to_seconds() * duration_scale, fps)
                .map_err(AnimError::Clock)?
        }
    };
    let Some((_, end)) = config.time_span else {
        return Ok(derived);
    };
    if !derived.is_frame_native() {
        return FrameDuration::new(derived.to_seconds().max(end), fps).map_err(AnimError::Clock);
    }
    let span = FrameDuration::new(end, fps).map_err(AnimError::Clock)?;
    Ok(if span.cmp_duration(&derived).is_gt() {
        span.into_frame_native()
    } else {
        derived
    })
}

/// The shared construction step: the timing table, the derived run time, and
/// the group mobject the composition animates.
fn assemble(
    stage: &mut Stage,
    animations: &[Box<dyn Animation>],
    lag_ratio: f64,
    group: Option<Mob>,
) -> Result<(Vec<Interval>, f64, Mob), AnimError> {
    let run_times: Vec<f64> = animations.iter().map(|a| a.get_run_time()).collect();
    let timings = build_timings(&run_times, lag_ratio);
    let end = max_end_time(&timings);
    let group = match group {
        Some(existing) => {
            if !stage.contains(existing) {
                return Err(AnimError::StaleHandle(existing));
            }
            existing
        }
        None => {
            // Validate every member before allocating the root or installing
            // parent edges. A later stale member must leave no partial group.
            if animations
                .iter()
                .any(|animation| !stage.contains(animation.state().mobject()))
            {
                return Err(StageError::StaleHandle.into());
            }
            // The Reference's `VGroup(*remove_list_redundancies(mobs))` when
            // every animated mobject is a VMobject, `Group(...)` otherwise
            // (composition.py:44-51): one fresh container over the distinct
            // animated mobjects, in first-appearance order. A vector record
            // schema is what makes a mobject a VMobject here.
            let all_vector = animations.iter().all(|animation| {
                stage
                    .get(animation.state().mobject())
                    .is_some_and(|entry| entry.buffer.schema().offset("fill_rgba").is_some())
            });
            let container = stage.add(if all_vector {
                // A point-free VGroup owns its constructor style. Seed only
                // this root's phantom row before attaching the members.
                let mut vector = Mobject::vector_from_points(&[]);
                let fill = DEFAULT_VMOBJECT_FILL_COLOR;
                let stroke = DEFAULT_VMOBJECT_STROKE_COLOR;
                vector.buffer.write_color_lanes(
                    "fill_rgba",
                    Some([fill.r, fill.g, fill.b]),
                    Some(0.0),
                );
                vector.buffer.write_color_lanes(
                    "stroke_rgba",
                    Some([stroke.r, stroke.g, stroke.b]),
                    Some(1.0),
                );
                vector
                    .buffer
                    .write_scalar_lanes("stroke_width", DEFAULT_STROKE_WIDTH);
                vector.buffer.write_scalar_lanes("fill_border_width", 0.0);
                vector
            } else {
                Mobject::new()
            });
            let mut seen: Vec<Mob> = Vec::with_capacity(animations.len());
            for animation in animations {
                let mob = animation.state().mobject();
                if seen.contains(&mob) {
                    continue;
                }
                seen.push(mob);
                stage.attach(container, mob)?;
            }
            container
        }
    };
    Ok((timings, end, group))
}

/// The composition's own alpha → a position on its internal timeline: the
/// one normalized-alpha pipeline (`time_span` re-window, then the rate
/// curve), scaled by `max_end_time`.
pub(crate) fn timeline_position(config: &AnimConfig, alpha: f64, max_end_time: f64) -> f64 {
    let spanned = time_spanned_alpha(alpha, config.run_time, config.time_span);
    config.rate_func.eval(spanned) * max_end_time
}

pub(crate) fn timeline_frame_position(
    state: &AnimState,
    frame: f64,
    fps: u32,
    max_end: f64,
) -> f64 {
    if let Some(duration) = state.frame_units()
        && state.config.time_span.is_none()
        && state.config.rate_func.is_linear()
    {
        // An unscaled composition keeps the incoming frame verbatim. For
        // a scaled composition divide last, so integral products at a
        // member boundary are not perturbed by a rounded scale factor.
        if max_end == duration {
            frame
        } else {
            let product = frame * max_end;
            if product.is_finite() {
                product / duration
            } else {
                // A finite seconds-based member may be compressed into a
                // short frame-native group. Its internal extent can exceed
                // f64::MAX / frame even though the normalized position fits.
                (frame / duration) * max_end
            }
        }
    } else {
        timeline_position(&state.config, state.frame_alpha(frame, fps), max_end)
    }
}

pub(crate) fn exact_position_from_alpha(
    state: &AnimState,
    alpha: f64,
    timings: &ExactTimings,
) -> Result<(FramePosition, u32), AnimError> {
    // Explicit normalized-alpha calls (including finish) already carry the
    // endpoint intent. Do not divide through the outer duration: zero-frame
    // compositions must still walk their children at the final alpha.
    let spanned = time_spanned_alpha(alpha, state.config.run_time, state.config.time_span);
    let position = timings.position_from_rate_alpha(state.config.rate_func.eval(spanned))?;
    Ok((position, timings.fps))
}

/// The constructor-surface defaults every composition shares: the derived
/// run time and the identity rate curve (see the module note on BN-11).
fn group_config(name: &str, run_time: f64, lag_ratio: f64) -> AnimConfig {
    AnimConfig {
        run_time,
        lag_ratio,
        rate_func: RateFunc::linear(),
        name: name.to_owned(),
        ..AnimConfig::default()
    }
}

// ---------------------------------------------------------- AnimationGroup

/// `AnimationGroup` (composition.py:27): members progress together on one
/// internal timeline, spread by `lag_ratio`.
///
/// Every member is begun eagerly (the Reference's `begin`), so each member's
/// starting copy freezes the state the *composition* started from — which is
/// what makes simultaneous members independent. [`Succession`] is the
/// operator that needs the opposite (each member starting from the previous
/// one's result), and it begins just in time for exactly that reason.
pub struct AnimationGroup {
    state: AnimState,
    animations: Vec<Box<dyn Animation>>,
    timings: Vec<Interval>,
    max_end_time: f64,
    updater_error: Option<AnimError>,
    begun: usize,
    finished: usize,
    layout_lag_ratio: f64,
    duration_scale: f64,
    timing_run_time: f64,
    run_time_override: bool,
    frame_timings: Option<Vec<Interval>>,
    max_frame_end: Option<f64>,
    exact_timings: Option<Arc<ExactTimings>>,
}

/// Authored controls needed to rebuild a closed group's prepared timing.
/// The presentation `run_time` alone loses frame-native provenance, explicit
/// overrides and the distinction between layout lag and family lag.
#[derive(Clone, Copy)]
pub(crate) struct GroupContinuationControls {
    pub(crate) layout_lag_ratio: f64,
    pub(crate) duration_scale: f64,
    pub(crate) timing_run_time: f64,
    pub(crate) run_time_override: bool,
}

/// Native lifecycle ownership, separate from interpolation purity. A fresh
/// member has bound timing but has not executed its just-in-time begin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContinuationPhase {
    Fresh,
    Prepared,
    Finished,
}

struct ContinuedGroupTiming {
    state: AnimState,
    layout: ResolvedTimings,
    max_end_time: f64,
    max_frame_end: Option<f64>,
}

/// Re-derive the original bind from closed children. No child is re-prepared:
/// an explicit seconds override with a time span has already widened its
/// public run_time at begin, while its original sampling denominator must
/// remain intact. The stored timing_run_time recovers that pre-begin value.
fn continued_group_timing(
    state: &AnimState,
    animations: &[Box<dyn Animation>],
    controls: GroupContinuationControls,
    fps: u32,
    begun: bool,
) -> Result<ContinuedGroupTiming, AnimError> {
    let invalid = || AnimError::InvalidFramePhase("inconsistent native group continuation timing");
    if !controls.layout_lag_ratio.is_finite()
        || !controls.duration_scale.is_finite()
        || controls.duration_scale < 0.0
        || !controls.timing_run_time.is_finite()
    {
        return Err(invalid());
    }
    let mut prepared = state.clone();
    prepared.config.run_time = controls.timing_run_time;
    let authored_seconds = (controls.run_time_override
        && prepared.config.run_time_frames.is_none())
    .then_some(controls.timing_run_time);
    let layout = resolve_timings(
        animations,
        controls.layout_lag_ratio,
        fps,
        prepared.config.run_time_frames.is_some(),
    )?;
    let duration = group_duration(
        &prepared.config,
        layout.duration.clone(),
        controls.run_time_override,
        controls.duration_scale,
        fps,
    )?;
    let max_end_time = if layout.frames.is_some() {
        layout.duration.to_seconds()
    } else {
        max_end_time(&layout.seconds)
    };
    let max_frame_end = layout
        .frames
        .as_ref()
        .map(|_| layout.duration.frame_units());
    if !controls.run_time_override && prepared.config.run_time_frames.is_none() {
        prepared.config.run_time = duration.to_seconds();
    }
    prepared.bind_duration(&duration);
    if let Some(seconds) = authored_seconds {
        if prepared.config.time_span.is_some() {
            let sampling = FrameDuration::new(seconds, fps).map_err(AnimError::Clock)?;
            prepared.bind_duration(&sampling);
        }
        prepared.config.run_time = seconds;
    }
    if prepared.config.run_time.to_bits() != controls.timing_run_time.to_bits() {
        return Err(invalid());
    }
    if begun && let Some((_, end)) = prepared.config.time_span {
        prepared.config.run_time = prepared.config.run_time.max(end);
    }
    if prepared.config.run_time.to_bits() != state.config.run_time.to_bits() {
        return Err(invalid());
    }
    Ok(ContinuedGroupTiming {
        state: prepared,
        layout,
        max_end_time,
        max_frame_end,
    })
}

fn same_intervals(a: &[Interval], b: &[Interval]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            a.start.to_bits() == b.start.to_bits() && a.end.to_bits() == b.end.to_bits()
        })
}

fn same_exact_timings(a: &Option<Arc<ExactTimings>>, b: &Option<Arc<ExactTimings>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.fps == b.fps
                && a.intervals.len() == b.intervals.len()
                && a.max_end
                    .checked_cmp(&b.max_end)
                    .is_ok_and(|order| order.is_eq())
                && a.intervals.iter().zip(&b.intervals).all(|(a, b)| {
                    a.start
                        .checked_cmp(&b.start)
                        .is_ok_and(|order| order.is_eq())
                        && a.end.checked_cmp(&b.end).is_ok_and(|order| order.is_eq())
                })
        }
        _ => false,
    }
}

impl AnimationGroup {
    pub(crate) fn declaration_is_fresh(&self) -> bool {
        self.begun == 0
            && self.finished == 0
            && self.updater_error.is_none()
            && self.frame_timings.is_none()
            && self.max_frame_end.is_none()
            && self.exact_timings.is_none()
    }

    pub(crate) fn continuation_controls(&self) -> GroupContinuationControls {
        GroupContinuationControls {
            layout_lag_ratio: self.layout_lag_ratio,
            duration_scale: self.duration_scale,
            timing_run_time: self.timing_run_time,
            run_time_override: self.run_time_override,
        }
    }

    /// The caller clones only dynamically verified native children. This
    /// copies data without invoking a user hook or constructing a new family.
    pub(crate) fn clone_for_continuation(&self, animations: Vec<Box<dyn Animation>>) -> Self {
        Self {
            state: self.state.clone(),
            animations,
            timings: self.timings.clone(),
            max_end_time: self.max_end_time,
            updater_error: self.updater_error.clone(),
            begun: self.begun,
            finished: self.finished,
            layout_lag_ratio: self.layout_lag_ratio,
            duration_scale: self.duration_scale,
            timing_run_time: self.timing_run_time,
            run_time_override: self.run_time_override,
            frame_timings: self.frame_timings.clone(),
            max_frame_end: self.max_frame_end,
            exact_timings: self.exact_timings.clone(),
        }
    }

    pub(crate) fn continuation_lifecycle_valid(&self, stage: &Stage) -> bool {
        self.begun == self.animations.len()
            && self.finished == 0
            && self.updater_error.is_none()
            && self.state.starting_mobject().is_none()
            && self.state.families().is_empty()
            && !self.state.mobject_was_updating()
            && stage.is_animating(self.state.mobject())
    }

    pub(crate) fn continuation_timing_valid(&self, fps: u32) -> bool {
        self.closed_timing_valid(fps, ContinuationPhase::Prepared)
    }

    pub(crate) fn closed_timing_valid(&self, fps: u32, phase: ContinuationPhase) -> bool {
        let Ok(expected) = continued_group_timing(
            &self.state,
            &self.animations,
            self.continuation_controls(),
            fps,
            phase != ContinuationPhase::Fresh,
        ) else {
            return false;
        };
        self.state.prepared_duration() == expected.state.prepared_duration()
            && self.state.frame_units().map(f64::to_bits)
                == expected.state.frame_units().map(f64::to_bits)
            && same_intervals(&self.timings, &expected.layout.seconds)
            && match (&self.frame_timings, &expected.layout.frames) {
                (None, None) => true,
                (Some(a), Some(b)) => same_intervals(a, b),
                _ => false,
            }
            && self.max_end_time.to_bits() == expected.max_end_time.to_bits()
            && self.max_frame_end.map(f64::to_bits) == expected.max_frame_end.map(f64::to_bits)
            && same_exact_timings(&self.exact_timings, &expected.layout.exact)
    }

    /// Rebuild a known eager group's executable carrier from data. Every
    /// child has already been decoded and its arena handles rebound; no
    /// begin/setup/interpolate hook runs and no mobject is allocated.
    pub(crate) fn from_continuation(
        state: AnimState,
        animations: Vec<Box<dyn Animation>>,
        controls: GroupContinuationControls,
        fps: u32,
    ) -> Result<Self, AnimError> {
        Self::from_closed_continuation(
            state,
            animations,
            controls,
            fps,
            ContinuationPhase::Prepared,
        )
    }

    pub(crate) fn closed_lifecycle_valid(&self, phase: ContinuationPhase) -> bool {
        let begun = if phase == ContinuationPhase::Fresh {
            0
        } else {
            self.animations.len()
        };
        let finished = if phase == ContinuationPhase::Finished {
            begun
        } else {
            0
        };
        self.begun == begun
            && self.finished == finished
            && self.updater_error.is_none()
            && self.state.starting_mobject().is_none()
            && self.state.families().is_empty()
            && !self.state.mobject_was_updating()
    }

    pub(crate) fn from_closed_continuation(
        state: AnimState,
        animations: Vec<Box<dyn Animation>>,
        controls: GroupContinuationControls,
        fps: u32,
        phase: ContinuationPhase,
    ) -> Result<Self, AnimError> {
        let restored = continued_group_timing(
            &state,
            &animations,
            controls,
            fps,
            phase != ContinuationPhase::Fresh,
        )?;
        let begun = if phase == ContinuationPhase::Fresh {
            0
        } else {
            animations.len()
        };
        let finished = if phase == ContinuationPhase::Finished {
            begun
        } else {
            0
        };
        Ok(Self {
            state: restored.state,
            begun,
            animations,
            timings: restored.layout.seconds,
            max_end_time: restored.max_end_time,
            updater_error: None,
            finished,
            layout_lag_ratio: controls.layout_lag_ratio,
            duration_scale: controls.duration_scale,
            timing_run_time: controls.timing_run_time,
            run_time_override: controls.run_time_override,
            frame_timings: restored.layout.frames,
            max_frame_end: restored.max_frame_end,
            exact_timings: restored.layout.exact,
        })
    }

    /// `AnimationGroup(*animations)` — simultaneous (`lag_ratio = 0`), run
    /// time derived from the members. An empty member list is valid: its
    /// timeline has length zero, and an explicit run-time override still
    /// participates in the ordinary scene clock and container lifecycle.
    ///
    /// # Errors
    /// [`AnimError::Stage`] if a member's mobject cannot join the container.
    pub fn new(stage: &mut Stage, animations: Vec<Box<dyn Animation>>) -> Result<Self, AnimError> {
        Self::with_lag_ratio(stage, animations, 0.0)
    }

    /// `AnimationGroup(*animations, lag_ratio=…)`.
    ///
    /// # Errors
    /// As [`AnimationGroup::new`].
    pub fn with_lag_ratio(
        stage: &mut Stage,
        animations: Vec<Box<dyn Animation>>,
        lag_ratio: f64,
    ) -> Result<Self, AnimError> {
        Self::in_group(stage, animations, lag_ratio, None)
    }

    /// The full constructor surface, including the Reference's `group=`
    /// parameter: an explicit container mobject to animate instead of a
    /// fresh one over the members' mobjects (this is how `LaggedStartMap`
    /// keeps the caller's group).
    ///
    /// # Errors
    /// As [`AnimationGroup::new`], plus [`AnimError::StaleHandle`] for a
    /// dead `group` handle.
    pub fn in_group(
        stage: &mut Stage,
        animations: Vec<Box<dyn Animation>>,
        lag_ratio: f64,
        group: Option<Mob>,
    ) -> Result<Self, AnimError> {
        let (timings, max_end_time, group) = assemble(stage, &animations, lag_ratio, group)?;
        Ok(Self {
            state: AnimState::new(
                group,
                group_config("AnimationGroup", max_end_time, lag_ratio),
            ),
            animations,
            timings,
            max_end_time,
            updater_error: None,
            begun: 0,
            finished: 0,
            layout_lag_ratio: lag_ratio,
            duration_scale: 1.0,
            timing_run_time: max_end_time,
            run_time_override: false,
            frame_timings: None,
            max_frame_end: None,
            exact_timings: None,
        })
    }

    /// Override the derived run time (the Reference's explicit `run_time=`,
    /// which replaces its `-1` "sum of the inputs" sentinel). The internal
    /// timeline is unchanged — the composition simply plays over a
    /// different wall-clock duration.
    #[must_use]
    pub fn with_run_time(mut self, run_time: f64) -> Self {
        self.state.config.run_time = run_time;
        self.state.config.run_time_frames = None;
        self.run_time_override = true;
        self
    }

    /// Scale the duration derived from the members, before `time_span`
    /// widening. Explicit seconds or frame overrides take precedence.
    ///
    /// Frame-native extents use the exact binary value of `scale`, without
    /// rounding each member to a whole frame. Seconds-only groups retain
    /// their existing floating-point multiplication. Non-finite or negative
    /// factors are refused when the timing is resolved.
    #[must_use]
    pub fn with_duration_scale(mut self, scale: f64) -> Self {
        self.duration_scale = scale;
        self
    }

    fn duration_scale(&self) -> f64 {
        self.duration_scale
    }

    /// Override the derived duration with exactly this many scene frames.
    #[must_use]
    pub fn with_run_time_frames(mut self, frames: u64) -> Self {
        self.state.config.run_time_frames = Some(frames);
        self
    }

    /// Rename the composition (the constructor surface's `name`).
    #[must_use]
    pub fn with_name(mut self, name: &str) -> Self {
        self.state.config.name = name.to_owned();
        self
    }

    /// Replace the rate curve shaping the composition's timeline.
    #[must_use]
    pub fn with_rate_func(mut self, rate_func: RateFunc) -> Self {
        self.state.config.rate_func = rate_func;
        self
    }

    /// The composed members, in argument order.
    #[must_use]
    pub fn animations(&self) -> &[Box<dyn Animation>] {
        &self.animations
    }

    /// The interval table (`anims_with_timings`), member for member.
    #[must_use]
    pub fn timings(&self) -> &[Interval] {
        &self.timings
    }

    /// The internal timeline's length — the Reference's `max_end_time`.
    #[must_use]
    pub fn max_end_time(&self) -> f64 {
        self.max_end_time
    }

    pub(crate) fn interpolation_timings(&self) -> &[Interval] {
        self.frame_timings.as_deref().unwrap_or(&self.timings)
    }

    pub(crate) fn interpolation_max_end(&self) -> f64 {
        self.max_frame_end.unwrap_or(self.max_end_time)
    }

    pub(crate) fn uses_frame_timings(&self) -> bool {
        self.frame_timings.is_some()
    }

    pub(crate) fn exact_timings(&self) -> Option<&Arc<ExactTimings>> {
        self.exact_timings.as_ref()
    }

    fn interpolate_exact_position(
        &mut self,
        stage: &mut Stage,
        position: &FramePosition,
        fps: u32,
        timings: &ExactTimings,
    ) -> Result<(), AnimError> {
        let error = self.deferred_error();
        if retain_animation_error(stage, &mut self.updater_error, error) {
            return Err(self
                .updater_error
                .clone()
                .expect("retained animation error"));
        }
        for (index, animation) in self.animations.iter_mut().enumerate() {
            let result = if let Some(local) = timings.interior_frame(index, position)? {
                animation.interpolate_at_position(stage, &local, fps)
            } else {
                animation.interpolate(stage, timings.sub_alpha(index, position)?);
                Ok(())
            };
            if let Err(error) = result {
                self.updater_error.get_or_insert(error);
            }
            if retain_animation_error(
                stage,
                &mut self.updater_error,
                child_error(animation.as_ref()),
            ) {
                return Err(self
                    .updater_error
                    .clone()
                    .expect("retained animation error"));
            }
        }
        Ok(())
    }

    fn interpolate_position(&mut self, stage: &mut Stage, time: f64, fps: Option<u32>) {
        let error = self.deferred_error();
        if retain_animation_error(stage, &mut self.updater_error, error) {
            return;
        }
        let timings = self.frame_timings.as_deref().unwrap_or(&self.timings);
        let frame_grid = fps.filter(|_| self.frame_timings.is_some());
        for (animation, interval) in self.animations.iter_mut().zip(timings) {
            if let Some(fps) = frame_grid
                && let Some(frame) = interval.interior_frame(time)
            {
                animation.interpolate_at_frame(stage, frame, fps);
            } else {
                animation.interpolate(stage, interval.sub_alpha(time));
            }
            if retain_animation_error(
                stage,
                &mut self.updater_error,
                child_error(animation.as_ref()),
            ) {
                return;
            }
        }
    }

    /// The container mobject the composition animates.
    #[must_use]
    pub fn group(&self) -> Mob {
        self.state.mobject()
    }
}

/// The composition-wide lifecycle pieces `AnimationGroup` and `Succession`
/// share verbatim.
macro_rules! composite_common {
    ($deferred:ident) => {
        fn state(&self) -> &AnimState {
            &self.state
        }

        fn state_mut(&mut self) -> &mut AnimState {
            &mut self.state
        }

        fn duration_on_grid(&self, fps: u32) -> Result<FrameDuration, AnimError> {
            let layout = resolve_timings(
                &self.animations,
                self.layout_lag_ratio,
                fps,
                self.state.config.run_time_frames.is_some(),
            )?;
            let explicit = self.run_time_override
                || self.state.config.run_time.to_bits() != self.timing_run_time.to_bits();
            group_duration(
                &self.state.config,
                layout.duration,
                explicit,
                self.duration_scale(),
                fps,
            )
        }

        fn prepare_timing(&mut self, fps: u32) -> Result<(), AnimError> {
            let explicit = self.run_time_override
                || self.state.config.run_time.to_bits() != self.timing_run_time.to_bits();
            let authored_seconds = (explicit && self.state.config.run_time_frames.is_none())
                .then_some(self.state.config.run_time);
            for animation in &mut self.animations {
                animation.prepare_timing(fps)?;
            }
            let layout = resolve_timings(
                &self.animations,
                self.layout_lag_ratio,
                fps,
                self.state.config.run_time_frames.is_some(),
            )?;
            let duration = group_duration(
                &self.state.config,
                layout.duration.clone(),
                explicit,
                self.duration_scale(),
                fps,
            )?;
            self.max_end_time = if layout.frames.is_some() {
                layout.duration.to_seconds()
            } else {
                max_end_time(&layout.seconds)
            };
            self.max_frame_end = layout
                .frames
                .as_ref()
                .map(|_| layout.duration.frame_units());
            self.timings = layout.seconds;
            self.frame_timings = layout.frames;
            self.exact_timings = layout.exact;
            if !explicit && self.state.config.run_time_frames.is_none() {
                self.state.config.run_time = duration.to_seconds();
            }
            self.state.bind_duration(&duration);
            if let Some(seconds) = authored_seconds {
                if self.state.config.time_span.is_some() {
                    // The seconds alpha pipeline multiplies by this authored
                    // run_time when applying a span. Its denominator must not
                    // become the widened duration used by the frame clock.
                    let sampling = FrameDuration::new(seconds, fps).map_err(AnimError::Clock)?;
                    self.state.bind_duration(&sampling);
                }
                // Native timing's projected seconds are only presentation.
                // Reusing them as an explicit override can add a frame when
                // this animation is prepared again or at a different fps.
                self.state.config.run_time = seconds;
            }
            self.timing_run_time = self.state.config.run_time;
            self.run_time_override = explicit;
            Ok(())
        }

        fn composition_timing(&self) -> Option<CompositionTiming> {
            Some(CompositionTiming {
                intervals: self.frame_timings.as_ref().unwrap_or(&self.timings).clone(),
                max_end: self.max_frame_end.unwrap_or(self.max_end_time),
                frame_native: self.frame_timings.is_some(),
                state: self.state.clone(),
                exact: self.exact_timings.clone(),
            })
        }

        fn interpolate_at_time(
            &mut self,
            stage: &mut Stage,
            time: crate::RationalTime,
        ) -> Result<(), AnimError> {
            self.interpolate_at_position(
                stage,
                &FramePosition::from_frame(time.frames()),
                time.fps(),
            )
        }

        fn update_rate_info(
            &mut self,
            run_time: Option<f64>,
            rate_func: Option<RateFunc>,
            lag_ratio: Option<f64>,
        ) {
            if let Some(seconds) = run_time {
                self.state.config.run_time = seconds;
                self.state.config.run_time_frames = None;
                self.run_time_override = true;
            }
            if let Some(rate) = rate_func {
                self.state.config.rate_func = rate;
            }
            if let Some(lag) = lag_ratio {
                self.state.config.lag_ratio = lag;
            }
        }

        fn collect_resumed_updater_mobjects(&self, out: &mut Vec<Mob>) {
            for animation in &self.animations {
                animation.collect_resumed_updater_mobjects(out);
            }
        }

        /// A composition has no zipped family table: it interpolates
        /// *through its members*, each of which runs its own pipeline over
        /// its own families. This slot is unreachable for compositions and
        /// deliberately does nothing.
        fn interpolate_submobject(&mut self, _stage: &mut Stage, _mobs: &[Mob], _sub_alpha: f64) {}

        /// The container plus every member's own mobject inventory. The
        /// Reference reports only the container; the purity classifier
        /// (§9.5) scans this list for updaters, and a member's starting or
        /// target copy is exactly the kind of animation-owned mobject that
        /// ticks every frame without being rooted — so hiding them here
        /// would be a misclassification risk (R20).
        fn all_mobjects(&self) -> Vec<Mob> {
            let mut out = vec![self.state.mobject()];
            for animation in &self.animations {
                for mob in animation.all_mobjects() {
                    if !out.contains(&mob) {
                        out.push(mob);
                    }
                }
            }
            out
        }

        /// The pre-begin closure is recursive and deliberately broader than
        /// the interpolation inventory: member targets and other auxiliary
        /// handles may not join the composition container.
        fn preflight_mobjects(&self) -> Vec<Mob> {
            let mut out = vec![self.state.mobject()];
            for animation in &self.animations {
                for mob in animation.preflight_mobjects() {
                    if !out.contains(&mob) {
                        out.push(mob);
                    }
                }
            }
            out
        }

        /// Validate the container and every nested member before the scene
        /// publishes its play lifecycle. This is especially load-bearing for
        /// `Succession`: later members begin just in time, but their static
        /// handles and timing contracts are knowable before frame zero.
        fn validate_begin(&self, stage: &Stage) -> Result<(), AnimError> {
            validate_begin_state(&self.state, stage, [self.state.mobject()])?;
            for animation in &self.animations {
                animation.validate_begin(stage)?;
            }
            Ok(())
        }

        fn can_replay_interpolation(&self) -> bool {
            self.animations
                .iter()
                .all(|animation| animation.can_replay_interpolation())
        }

        /// The Reference's `AnimationGroup.clean_up_from_scene`: removal is
        /// each member's own decision, never the container's.
        fn clean_up_from_scene(&mut self, stage: &mut Stage) {
            let error = self.deferred_error();
            if retain_animation_error(stage, &mut self.$deferred, error) {
                return;
            }
            for animation in &mut self.animations {
                animation.clean_up_from_scene(stage);
                if retain_animation_error(
                    stage,
                    &mut self.$deferred,
                    child_error(animation.as_ref()),
                ) {
                    return;
                }
            }
        }
    };
}

impl Animation for AnimationGroup {
    composite_common!(updater_error);

    fn freeze_interpolation(&self) -> Option<crate::pure_frame::FrozenAnimation> {
        crate::pure_frame::FrozenAnimation::group(self)
    }

    fn prepare_interpolation_replay(&mut self) {
        for animation in &mut self.animations {
            animation.prepare_interpolation_replay();
        }
    }

    /// Eagerly begun groups have every member's frozen inputs in the segment
    /// begin snapshot, so purity composes by conjunction.
    fn effect_signature(&self) -> AnimationSignature {
        if self
            .animations
            .iter()
            .all(|animation| matches!(animation.effect_signature(), AnimationSignature::Pure))
        {
            AnimationSignature::Pure
        } else {
            AnimationSignature::Unclassified
        }
    }

    /// The Reference's `AnimationGroup.begin`: mark the container animating,
    /// then begin every member. No starting copy and no zero-interpolate at
    /// this level — each member's own `begin` already lands it at its zero,
    /// which is where the composition's timeline starts it too.
    fn begin(&mut self, stage: &mut Stage) -> Result<(), AnimError> {
        // A refused retry must not erase the previous attempted lifetimes.
        check_updater_error(stage)?;
        self.updater_error = None;
        self.begun = 0;
        self.finished = 0;
        begin_composite(&mut self.state, stage)?;
        for animation in &mut self.animations {
            // A failing zero sample may already have suspended its family.
            // Abort owns that attempted lifetime, but never an unbegun sibling.
            self.begun += 1;
            let result = animation.begin(stage);
            if retain_animation_error(
                stage,
                &mut self.updater_error,
                child_error(animation.as_ref()),
            ) {
                return Err(self
                    .updater_error
                    .clone()
                    .expect("retained animation error"));
            }
            if let Err(error) = result {
                self.updater_error = Some(error.clone());
                return Err(error);
            }
        }
        Ok(())
    }

    /// The Reference's `AnimationGroup.interpolate`, with the group's own
    /// normalized-alpha pipeline in front of it (BN-11).
    fn interpolate(&mut self, stage: &mut Stage, alpha: f64) {
        let error = self.deferred_error();
        if retain_animation_error(stage, &mut self.updater_error, error) {
            return;
        }
        if let Some(timings) = self.exact_timings.clone() {
            let result = exact_position_from_alpha(&self.state, alpha, &timings).and_then(
                |(position, fps)| self.interpolate_exact_position(stage, &position, fps, &timings),
            );
            if let Err(error) = result {
                self.updater_error.get_or_insert(error);
            }
            return;
        }
        let time = timeline_position(&self.state.config, alpha, self.interpolation_max_end());
        self.interpolate_position(stage, time, None);
    }

    fn interpolate_at_frame(&mut self, stage: &mut Stage, frame: f64, fps: u32) {
        let error = self.deferred_error();
        if retain_animation_error(stage, &mut self.updater_error, error) {
            return;
        }
        if self.exact_timings.is_some() {
            let result = FramePosition::from_f64(frame)
                .map_err(AnimError::Clock)
                .and_then(|position| self.interpolate_at_position(stage, &position, fps));
            if let Err(error) = result {
                self.updater_error.get_or_insert(error);
            }
            return;
        }
        let time = timeline_frame_position(&self.state, frame, fps, self.interpolation_max_end());
        self.interpolate_position(stage, time, Some(fps));
    }

    fn interpolate_at_position(
        &mut self,
        stage: &mut Stage,
        position: &FramePosition,
        fps: u32,
    ) -> Result<(), AnimError> {
        let error = self.deferred_error();
        if retain_animation_error(stage, &mut self.updater_error, error) {
            return Err(self
                .updater_error
                .clone()
                .expect("retained animation error"));
        }
        let Some(timings) = self.exact_timings.clone() else {
            self.interpolate_at_frame(stage, position.to_f64(), fps);
            return self.deferred_error().map_or(Ok(()), Err);
        };
        let position = timings.position(&self.state, position, fps)?;
        self.interpolate_exact_position(stage, &position, fps, &timings)
    }

    /// The Reference's `AnimationGroup.update_mobjects`: every member ticks
    /// its own animation-owned mobjects.
    fn update_mobjects(&mut self, stage: &mut Stage, dt: f64) {
        let error = self.deferred_error();
        if retain_animation_error(stage, &mut self.updater_error, error) {
            return;
        }
        for animation in &mut self.animations {
            animation.update_mobjects(stage, dt);
            if retain_animation_error(
                stage,
                &mut self.updater_error,
                child_error(animation.as_ref()),
            ) {
                return;
            }
        }
    }

    /// The Reference's `AnimationGroup.finish`: every member lands on its
    /// own `final_alpha_value` (see the module note), then the container
    /// stops animating.
    fn finish(&mut self, stage: &mut Stage) {
        let error = self.deferred_error();
        if !retain_animation_error(stage, &mut self.updater_error, error) {
            for (index, animation) in self.animations.iter_mut().enumerate() {
                animation.finish(stage);
                // Finish owns its cleanup even when an endpoint or resumed
                // updater fails. Abort must visit only later begun siblings.
                self.finished = index + 1;
                if retain_animation_error(
                    stage,
                    &mut self.updater_error,
                    child_error(animation.as_ref()),
                ) {
                    break;
                }
            }
        }
        if self.updater_error.is_some() {
            self.abort(stage);
        } else {
            stage.set_animating_status(self.state.mobject(), false, true);
        }
    }

    fn abort(&mut self, stage: &mut Stage) {
        let error = self.deferred_error();
        retain_animation_error(stage, &mut self.updater_error, error);
        for animation in self
            .animations
            .iter_mut()
            .take(self.begun)
            .skip(self.finished)
        {
            animation.abort(stage);
        }
        self.finished = self.begun;
        stage.set_animating_status(self.state.mobject(), false, true);
    }

    /// A member's deferred failure (a nested [`Succession`], say) surfaces
    /// through the composition that contains it.
    fn deferred_error(&self) -> Option<AnimError> {
        self.updater_error
            .clone()
            .or_else(|| self.state.config.rate_func.error())
            .or_else(|| {
                self.animations
                    .iter()
                    .find_map(|animation| child_error(animation.as_ref()))
            })
    }

    fn has_preparing_rate(&self) -> bool {
        self.state.config.rate_func.is_preparing()
            || self
                .animations
                .iter()
                .any(|animation| animation.has_preparing_rate())
    }
}

/// The composition-level opening of `begin`: the `time_span` widening the
/// canonical sequence performs, plus the container's animating status. The
/// leaf steps (starting copy, zipped families, zero-interpolate) have no
/// meaning for a container that owns no records.
fn begin_composite(state: &mut AnimState, stage: &mut Stage) -> Result<(), AnimError> {
    check_updater_error(stage)?;
    if let Some((start, end)) = state.config.time_span {
        if end <= start {
            return Err(AnimError::InvalidTimeSpan { start, end });
        }
        state.config.run_time = state.config.run_time.max(end);
    }
    let group = state.mobject();
    if !stage.contains(group) {
        return Err(AnimError::StaleHandle(group));
    }
    stage.set_animating_status(group, true, true);
    Ok(())
}

/// Keep the first composition failure sticky and observe Stage's updater
/// channel before crossing another callback boundary.
fn retain_updater_error(stage: &Stage, deferred: &mut Option<AnimError>) -> bool {
    if deferred.is_some() {
        return true;
    }
    if let Err(error) = check_updater_error(stage) {
        if deferred.is_none() {
            *deferred = Some(error);
        }
        return true;
    }
    false
}

/// A custom deferred-error hook may omit its configured rate's failure.
/// Both channels must stop the composition before another child runs.
fn child_error(animation: &dyn Animation) -> Option<AnimError> {
    animation
        .deferred_error()
        .or_else(|| animation.state().config.rate_func.error())
}

/// Void animation hooks may retain their own failure independently of Stage.
/// Record it before visiting the next sibling, resuming updaters or removing
/// objects; a later callback must never replace the first refusal.
fn retain_animation_error(
    stage: &Stage,
    deferred: &mut Option<AnimError>,
    error: Option<AnimError>,
) -> bool {
    if retain_updater_error(stage, deferred) {
        return true;
    }
    *deferred = error;
    deferred.is_some()
}

// --------------------------------------------------------------- Succession

/// `Succession` (composition.py:124): members run strictly one after
/// another (`lag_ratio = 1`), each begun **just in time**.
///
/// Just-in-time `begin` is the whole point of the operator: member *k*'s
/// starting copy must freeze the state member *k-1* left behind, so
/// `Succession(Transform(m, a), Transform(m, b))` walks `m → a → b` instead
/// of snapping back to `m`'s original records. It is also why `Succession`
/// carries a [`Animation::deferred_error`]: `interpolate` has no error
/// channel, and a member whose `begin` fails mid-composition records the
/// failure by name rather than continuing on stale state.
pub struct Succession {
    state: AnimState,
    animations: Vec<Box<dyn Animation>>,
    timings: Vec<Interval>,
    max_end_time: f64,
    pub(crate) active: usize,
    deferred: Option<AnimError>,
    pub(crate) playback: Vec<MemberPlayback>,
    pub(crate) replayable: bool,
    pub(crate) replaying: bool,
    pub(crate) last_time: Option<f64>,
    pub(crate) last_exact_position: Option<FramePosition>,
    layout_lag_ratio: f64,
    timing_run_time: f64,
    run_time_override: bool,
    frame_timings: Option<Vec<Interval>>,
    max_frame_end: Option<f64>,
    exact_timings: Option<Arc<ExactTimings>>,
}

/// At most three content checkpoints per initialized member, independent of
/// frame count. Lifecycle callbacks run once; revisiting a member restores its
/// already-prepared or already-finished content instead of calling them again.
#[derive(Clone)]
pub(crate) struct MemberPlayback {
    pub(crate) before: Option<MemberCheckpoint>,
    pub(crate) prepared: Option<MemberCheckpoint>,
    pub(crate) completed: Option<MemberCheckpoint>,
    pub(crate) finished: bool,
}

/// A visibility-changing native member still owns descendants detached from
/// its current root. Preserve their actual content and lifetime flags beside
/// the visible family, keeping each saved graph independently descendant-closed.
#[derive(Clone)]
pub(crate) struct MemberCheckpoint {
    pub(crate) primary: FamilyCheckpoint,
    pub(crate) detached: Vec<FamilyCheckpoint>,
}

impl MemberCheckpoint {
    fn capture(stage: &Stage, animation: &dyn Animation) -> Result<Self, StageError> {
        let root = animation.state().mobject();
        let primary = stage.checkpoint_family(root)?;
        let mut covered: HashSet<_> = stage.family(root).into_iter().collect();
        let mut detached = Vec::new();
        let mut pending = vec![animation];
        while let Some(animation) = pending.pop() {
            let any = animation as &dyn Any;
            if let Some(subsets) = any.downcast_ref::<crate::ShowIncreasingSubsets>() {
                for &child in &subsets.all_submobs {
                    if !covered.contains(&child) {
                        let checkpoint = stage.checkpoint_family(child)?;
                        covered.extend(stage.family(child));
                        detached.push(checkpoint);
                    }
                }
            } else {
                // Only closed native composition data is inspected. Unknown
                // wrappers retain their existing root-only checkpoint scope;
                // this traversal never invokes a user inventory callback.
                let children = if let Some(group) = any.downcast_ref::<AnimationGroup>() {
                    Some(group.animations())
                } else if let Some(succession) = any.downcast_ref::<Succession>() {
                    Some(succession.animations())
                } else {
                    any.downcast_ref::<crate::TransformMatchingParts>()
                        .map(crate::TransformMatchingParts::animations)
                };
                if let Some(children) = children {
                    pending.extend(children.iter().rev().map(|child| child.as_ref()));
                }
            }
        }
        Ok(Self { primary, detached })
    }

    pub(crate) fn root(&self) -> Mob {
        self.primary.root()
    }

    pub(crate) fn restore(&self, stage: &mut Stage) -> Result<(), AnimError> {
        if !self.primary.can_restore(stage)
            || self.detached.iter().any(|saved| !saved.can_restore(stage))
        {
            return Err(AnimError::Stage(StageError::StaleHandle));
        }
        stage.restore_family_checkpoint(&self.primary)?;
        for saved in &self.detached {
            stage.restore_family_checkpoint(saved)?;
        }
        Ok(())
    }

    fn restore_lifecycle(&self, stage: &mut Stage) -> Result<(), AnimError> {
        if !self.primary.can_restore(stage)
            || self.detached.iter().any(|saved| !saved.can_restore(stage))
        {
            return Err(AnimError::Stage(StageError::StaleHandle));
        }
        stage.restore_family_checkpoint_lifecycle(&self.primary)?;
        for saved in &self.detached {
            stage.restore_family_checkpoint_lifecycle(saved)?;
        }
        Ok(())
    }
}

pub(crate) struct SuccessionContinuation {
    pub(crate) active: usize,
    pub(crate) playback: Vec<MemberPlayback>,
    pub(crate) replayable: bool,
    pub(crate) replaying: bool,
    pub(crate) last_time: Option<f64>,
    pub(crate) last_exact_position: Option<FramePosition>,
}

impl Succession {
    pub(crate) fn closed_lifecycle_valid(&self, phase: ContinuationPhase, fps: u32) -> bool {
        if self.animations.is_empty()
            || self.deferred.is_some()
            || self.state.starting_mobject().is_some()
            || !self.state.families().is_empty()
            || self.state.mobject_was_updating()
        {
            return false;
        }
        let Ok(expected) = continued_group_timing(
            &self.state,
            &self.animations,
            self.declaration_controls(),
            fps,
            phase != ContinuationPhase::Fresh,
        ) else {
            return false;
        };
        if self.state.prepared_duration() != expected.state.prepared_duration()
            || self.state.frame_units().map(f64::to_bits)
                != expected.state.frame_units().map(f64::to_bits)
            || !same_intervals(&self.timings, &expected.layout.seconds)
            || !match (&self.frame_timings, &expected.layout.frames) {
                (None, None) => true,
                (Some(a), Some(b)) => same_intervals(a, b),
                _ => false,
            }
            || self.max_end_time.to_bits() != expected.max_end_time.to_bits()
            || self.max_frame_end.map(f64::to_bits) != expected.max_frame_end.map(f64::to_bits)
            || !same_exact_timings(&self.exact_timings, &expected.layout.exact)
        {
            return false;
        }
        if phase == ContinuationPhase::Fresh {
            return self.active == 0
                && self.playback.is_empty()
                && !self.replayable
                && !self.replaying
                && self.last_time.is_none()
                && self.last_exact_position.is_none();
        }
        if !self.replayable
            || self.playback.is_empty()
            || self.playback.len() > self.animations.len()
            || self.active >= self.playback.len()
            || (!self.replaying && self.active + 1 != self.playback.len())
        {
            return false;
        }
        let last = self.playback.len() - 1;
        for (index, member) in self.playback.iter().enumerate() {
            let root = self.animations[index].state().mobject();
            if member
                .before
                .as_ref()
                .is_none_or(|saved| saved.root() != root)
                || member
                    .prepared
                    .as_ref()
                    .is_none_or(|saved| saved.root() != root)
                || member
                    .completed
                    .as_ref()
                    .is_some_and(|saved| saved.root() != root)
                || member.completed.is_some() != member.finished
                || (index < last && !member.finished)
                || (phase == ContinuationPhase::Finished && !member.finished)
                || (phase == ContinuationPhase::Prepared && index == last && member.finished)
            {
                return false;
            }
        }
        match (&self.last_exact_position, self.last_time) {
            (Some(position), Some(time)) => self.exact_timings.as_ref().is_some_and(|timings| {
                position.to_f64().to_bits() == time.to_bits()
                    && timings.clamp_position(position).is_ok_and(|clamped| {
                        clamped
                            .checked_cmp(position)
                            .is_ok_and(|order| order.is_eq())
                    })
                    && timings
                        .member_at(position)
                        .is_ok_and(|index| index == Some(self.active))
            }),
            (None, Some(time)) => {
                time.is_finite()
                    && time >= 0.0
                    && time <= self.max_frame_end.unwrap_or(self.max_end_time)
                    && self.member_at(time) == self.active
            }
            (None, None) => self.active == 0 && self.playback.len() == 1,
            (Some(_), None) => false,
        }
    }

    /// Restore native playback ownership and exact timing without beginning
    /// a future member or replaying an already-finished lifecycle.
    pub(crate) fn from_closed_continuation(
        state: AnimState,
        animations: Vec<Box<dyn Animation>>,
        controls: GroupContinuationControls,
        fps: u32,
        phase: ContinuationPhase,
        playback: SuccessionContinuation,
    ) -> Result<Self, AnimError> {
        if controls.duration_scale != 1.0 {
            return Err(AnimError::InvalidFramePhase(
                "invalid succession duration scale",
            ));
        }
        let restored = continued_group_timing(
            &state,
            &animations,
            controls,
            fps,
            phase != ContinuationPhase::Fresh,
        )?;
        let value = Self {
            state: restored.state,
            animations,
            timings: restored.layout.seconds,
            max_end_time: restored.max_end_time,
            active: playback.active,
            deferred: None,
            playback: playback.playback,
            replayable: playback.replayable,
            replaying: playback.replaying,
            last_time: playback.last_time,
            last_exact_position: playback.last_exact_position,
            layout_lag_ratio: controls.layout_lag_ratio,
            timing_run_time: controls.timing_run_time,
            run_time_override: controls.run_time_override,
            frame_timings: restored.layout.frames,
            max_frame_end: restored.max_frame_end,
            exact_timings: restored.layout.exact,
        };
        if !value.closed_lifecycle_valid(phase, fps) {
            return Err(AnimError::InvalidFramePhase(
                "inconsistent succession playback history",
            ));
        }
        Ok(value)
    }

    /// A future schedule may retain this factory value only before timing or
    /// any just-in-time child lifecycle has initialized its private state.
    pub(crate) fn declaration_is_fresh(&self) -> bool {
        self.active == 0
            && self.deferred.is_none()
            && self.playback.is_empty()
            && !self.replayable
            && !self.replaying
            && self.last_time.is_none()
            && self.last_exact_position.is_none()
            && self.frame_timings.is_none()
            && self.max_frame_end.is_none()
            && self.exact_timings.is_none()
    }

    pub(crate) fn declaration_controls(&self) -> GroupContinuationControls {
        GroupContinuationControls {
            layout_lag_ratio: self.layout_lag_ratio,
            duration_scale: 1.0,
            timing_run_time: self.timing_run_time,
            run_time_override: self.run_time_override,
        }
    }

    /// Clone a checked fresh declaration without beginning any child or
    /// allocating a composition container in the live Stage.
    pub(crate) fn clone_for_declaration(&self, animations: Vec<Box<dyn Animation>>) -> Self {
        Self {
            state: self.state.clone(),
            animations,
            timings: self.timings.clone(),
            max_end_time: self.max_end_time,
            active: 0,
            deferred: None,
            playback: Vec::new(),
            replayable: false,
            replaying: false,
            last_time: None,
            last_exact_position: None,
            layout_lag_ratio: self.layout_lag_ratio,
            timing_run_time: self.timing_run_time,
            run_time_override: self.run_time_override,
            frame_timings: None,
            max_frame_end: None,
            exact_timings: None,
        }
    }

    /// Preserve a checked native sequence's actual first-member preparation.
    /// The caller proves the complete bounded tree before cloning any child;
    /// no constructor, begin hook or content restore runs on the live owner.
    pub(crate) fn clone_for_native_frames(&self, animations: Vec<Box<dyn Animation>>) -> Self {
        Self {
            state: self.state.clone(),
            animations,
            timings: self.timings.clone(),
            max_end_time: self.max_end_time,
            active: self.active,
            deferred: self.deferred.clone(),
            playback: self.playback.clone(),
            replayable: self.replayable,
            replaying: self.replaying,
            last_time: self.last_time,
            last_exact_position: self.last_exact_position.clone(),
            layout_lag_ratio: self.layout_lag_ratio,
            timing_run_time: self.timing_run_time,
            run_time_override: self.run_time_override,
            frame_timings: self.frame_timings.clone(),
            max_frame_end: self.max_frame_end,
            exact_timings: self.exact_timings.clone(),
        }
    }

    /// Only this container's cursor and controls; the native frame compiler
    /// separately proves every child and the total prepared-snapshot bound.
    pub(crate) fn native_frame_state_supported(&self, begun: bool) -> bool {
        self.active == 0
            && if begun {
                self.playback.len() == 1 && !self.playback[0].finished
            } else {
                self.playback.is_empty() && !self.replayable
            }
            && self.deferred.is_none()
            && !self.replaying
            && self.last_time.is_none()
            && self.last_exact_position.is_none()
            && self.state.config.rate_func.is_linear()
            && self.state.config.final_alpha_value.is_finite()
            && self.state.config.run_time.is_finite()
            && self
                .state
                .config
                .time_span
                .is_none_or(|(start, end)| start.is_finite() && end.is_finite() && end > start)
            && self.layout_lag_ratio.is_finite()
            && self.layout_lag_ratio >= 0.0
            && !self.animations.is_empty()
            && self.animations.len() <= 32
    }

    fn duration_scale(&self) -> f64 {
        1.0
    }

    /// `Succession(*animations)` — `lag_ratio = 1`.
    ///
    /// # Errors
    /// [`AnimError::EmptyComposition`] for an empty member list;
    /// otherwise as [`AnimationGroup::new`].
    pub fn new(stage: &mut Stage, animations: Vec<Box<dyn Animation>>) -> Result<Self, AnimError> {
        Self::with_lag_ratio(stage, animations, 1.0)
    }

    /// `Succession(*animations, lag_ratio=…)` — the Reference exposes the
    /// knob; anything below `1` overlaps neighbours, and the just-in-time
    /// begin then applies to whichever member the timeline is inside.
    ///
    /// # Errors
    /// As [`Succession::new`].
    pub fn with_lag_ratio(
        stage: &mut Stage,
        animations: Vec<Box<dyn Animation>>,
        lag_ratio: f64,
    ) -> Result<Self, AnimError> {
        Self::in_group(stage, animations, lag_ratio, None)
    }

    /// A succession over an existing container, preserving the root's
    /// identity, member order, style and auxiliary children during playback.
    ///
    /// # Errors
    /// As [`Succession::new`], plus [`AnimError::StaleHandle`] for a dead
    /// explicit `group` handle.
    pub fn in_group(
        stage: &mut Stage,
        animations: Vec<Box<dyn Animation>>,
        lag_ratio: f64,
        group: Option<Mob>,
    ) -> Result<Self, AnimError> {
        // Unlike a simultaneous group, a succession must have an active
        // member. Refuse before allocating a container or indexing member 0.
        if animations.is_empty() {
            return Err(AnimError::EmptyComposition);
        }
        let (timings, max_end_time, group) = assemble(stage, &animations, lag_ratio, group)?;
        Ok(Self {
            state: AnimState::new(group, group_config("Succession", max_end_time, lag_ratio)),
            animations,
            timings,
            max_end_time,
            active: 0,
            deferred: None,
            playback: Vec::new(),
            replayable: false,
            replaying: false,
            last_time: None,
            last_exact_position: None,
            layout_lag_ratio: lag_ratio,
            timing_run_time: max_end_time,
            run_time_override: false,
            frame_timings: None,
            max_frame_end: None,
            exact_timings: None,
        })
    }

    /// Override the derived run time.
    #[must_use]
    pub fn with_run_time(mut self, run_time: f64) -> Self {
        self.state.config.run_time = run_time;
        self.state.config.run_time_frames = None;
        self.run_time_override = true;
        self
    }

    /// Override the derived duration with exactly this many scene frames.
    #[must_use]
    pub fn with_run_time_frames(mut self, frames: u64) -> Self {
        self.state.config.run_time_frames = Some(frames);
        self
    }

    /// Replace the rate curve shaping the composition's timeline.
    #[must_use]
    pub fn with_rate_func(mut self, rate_func: RateFunc) -> Self {
        self.state.config.rate_func = rate_func;
        self
    }

    /// The composed members, in argument order.
    #[must_use]
    pub fn animations(&self) -> &[Box<dyn Animation>] {
        &self.animations
    }

    /// The interval table, member for member.
    #[must_use]
    pub fn timings(&self) -> &[Interval] {
        &self.timings
    }

    /// The internal timeline's length.
    #[must_use]
    pub fn max_end_time(&self) -> f64 {
        self.max_end_time
    }

    /// The index of the member the timeline is currently inside.
    #[must_use]
    pub fn active_index(&self) -> usize {
        self.active
    }

    /// The container mobject.
    #[must_use]
    pub fn group(&self) -> Mob {
        self.state.mobject()
    }

    /// The member whose window contains `time`: the last member that has
    /// started. Overlapping windows (`lag_ratio < 1`) resolve to the latest
    /// one started, which is the member the Reference's index arithmetic
    /// would also be inside.
    fn member_at(&self, time: f64) -> usize {
        let mut index = 0;
        for (i, interval) in self
            .frame_timings
            .as_deref()
            .unwrap_or(&self.timings)
            .iter()
            .enumerate()
        {
            if time >= interval.start {
                index = i;
            }
        }
        index
    }

    fn replay_sources_are_static(&self, stage: &Stage) -> bool {
        self.can_replay_interpolation()
            && self.animations.iter().all(|animation| {
                animation
                    .preflight_mobjects()
                    .into_iter()
                    .chain(animation.all_mobjects())
                    .all(|mob| !stage.has_updaters_in_family(mob))
            })
    }

    fn begin_member(&mut self, stage: &mut Stage, index: usize) -> Result<(), AnimError> {
        check_updater_error(stage)?;
        let before = self
            .replayable
            .then(|| MemberCheckpoint::capture(stage, self.animations[index].as_ref()))
            .transpose()?;
        // Own the attempted lifetime before calling user code. A canonical
        // begin may already have suspended the family when its zero sample
        // reports a deferred error; the segment's abort must still visit it.
        self.playback.push(MemberPlayback {
            before,
            prepared: None,
            completed: None,
            finished: false,
        });
        let begin = self.animations[index].begin(stage);
        check_updater_error(stage)?;
        begin?;
        if let Some(error) = child_error(self.animations[index].as_ref()) {
            return Err(error);
        }
        // A setup hook may have installed updaters on an auxiliary object.
        // Such state must never be silently reset by the content cache.
        self.replayable &= self.replay_sources_are_static(stage);
        self.playback[index].prepared = self
            .replayable
            .then(|| MemberCheckpoint::capture(stage, self.animations[index].as_ref()))
            .transpose()?;
        Ok(())
    }

    /// Rebuild a visited member's local context. Undo later members in reverse
    /// order, then apply finished predecessors in author order. This handles
    /// both disjoint mobjects and chains that mutate the same family, including
    /// alignments that changed its child topology or record schema.
    fn restore_member(&self, stage: &mut Stage, target: usize) -> Result<(), AnimError> {
        check_updater_error(stage)?;
        for member in self.playback.iter().rev() {
            if let Some(before) = &member.before {
                before.restore(stage)?;
            }
        }
        for member in self.playback.iter().take(target) {
            if let Some(completed) = &member.completed {
                completed.restore(stage)?;
            }
        }
        if let Some(prepared) = &self.playback[target].prepared {
            prepared.restore(stage)?;
        }
        Ok(())
    }

    fn finish_member(&mut self, stage: &mut Stage, index: usize) -> Result<(), AnimError> {
        check_updater_error(stage)?;
        if let Some(error) = child_error(self.animations[index].as_ref()) {
            return Err(error);
        }
        if self.playback[index].finished {
            if let Some(completed) = &self.playback[index].completed {
                completed.restore(stage)?;
            }
            return Ok(());
        }
        self.animations[index].finish(stage);
        // Finish has released this lifetime even if an updater failed. Keep
        // its partial content, but never cache that fault as a completed frame.
        self.playback[index].finished = true;
        check_updater_error(stage)?;
        if let Some(error) = child_error(self.animations[index].as_ref()) {
            return Err(error);
        }
        if self.replayable {
            self.playback[index].completed = Some(MemberCheckpoint::capture(
                stage,
                self.animations[index].as_ref(),
            )?);
        }
        Ok(())
    }

    /// First visits still walk and run every intermediate member. Revisits
    /// never begin an animation a second time, so setup/teardown effects and
    /// native starting copies retain their original lifetime.
    fn advance_to(&mut self, stage: &mut Stage, target: usize) {
        while self.playback.len() <= target && self.deferred.is_none() {
            let previous = self.playback.len() - 1;
            let result = (|| {
                if self.replayable && self.replaying {
                    self.restore_member(stage, previous)?;
                    self.animations[previous].prepare_interpolation_replay();
                }
                self.finish_member(stage, previous)?;
                self.active = previous + 1;
                self.begin_member(stage, self.active)
            })();
            if let Err(error) = result {
                self.deferred = Some(error);
            }
        }
    }

    fn interpolate_position(&mut self, stage: &mut Stage, time: f64, fps: Option<u32>) {
        let error = self.deferred_error();
        if retain_animation_error(stage, &mut self.deferred, error) || self.playback.is_empty() {
            return;
        }
        let time = clip(time, 0.0, self.max_frame_end.unwrap_or(self.max_end_time));
        self.replayable &= self.replay_sources_are_static(stage);
        if self.last_time.is_some_and(|last| time < last) {
            if !self.replayable {
                self.deferred = Some(AnimError::StatefulSuccessionRewind);
                return;
            }
            self.replaying = true;
        }
        let target = self.member_at(time);
        self.advance_to(stage, target);
        if self.deferred.is_some() {
            return;
        }
        if self.replayable && self.replaying {
            if let Err(error) = self.restore_member(stage, target) {
                self.deferred = Some(error);
                return;
            }
            self.animations[target].prepare_interpolation_replay();
        }
        self.active = target;
        let interval = self.frame_timings.as_deref().unwrap_or(&self.timings)[self.active];
        if let Some(fps) = fps.filter(|_| self.frame_timings.is_some())
            && let Some(frame) = interval.interior_frame(time)
        {
            self.animations[self.active].interpolate_at_frame(stage, frame, fps);
        } else {
            self.animations[self.active].interpolate(stage, interval.sub_alpha(time));
        }
        if retain_animation_error(
            stage,
            &mut self.deferred,
            child_error(self.animations[self.active].as_ref()),
        ) {
            return;
        }
        self.last_time = Some(time);
        self.last_exact_position = None;
    }

    fn interpolate_exact_position(
        &mut self,
        stage: &mut Stage,
        position: &FramePosition,
        fps: u32,
        timings: &ExactTimings,
    ) -> Result<(), AnimError> {
        let error = self.deferred_error();
        if retain_animation_error(stage, &mut self.deferred, error) {
            return Err(self.deferred.clone().expect("retained animation error"));
        }
        if self.playback.is_empty() {
            return Ok(());
        }
        let position = timings.clamp_position(position)?;
        self.replayable &= self.replay_sources_are_static(stage);
        if let Some(last) = &self.last_exact_position
            && position
                .checked_cmp(last)
                .map_err(AnimError::Clock)?
                .is_lt()
        {
            if !self.replayable {
                self.deferred = Some(AnimError::StatefulSuccessionRewind);
                return Err(AnimError::StatefulSuccessionRewind);
            }
            self.replaying = true;
        }
        let target = timings
            .member_at(&position)?
            .ok_or(AnimError::EmptyComposition)?;
        self.advance_to(stage, target);
        if let Some(error) = &self.deferred {
            return Err(error.clone());
        }
        if self.replayable && self.replaying {
            if let Err(error) = self.restore_member(stage, target) {
                self.deferred = Some(error.clone());
                return Err(error);
            }
            self.animations[target].prepare_interpolation_replay();
        }
        self.active = target;
        let result = if let Some(local) = timings.interior_frame(target, &position)? {
            self.animations[target].interpolate_at_position(stage, &local, fps)
        } else {
            self.animations[target].interpolate(stage, timings.sub_alpha(target, &position)?);
            Ok(())
        };
        if let Err(error) = result {
            self.deferred.get_or_insert(error);
        }
        if retain_animation_error(
            stage,
            &mut self.deferred,
            child_error(self.animations[target].as_ref()),
        ) {
            return Err(self.deferred.clone().expect("retained animation error"));
        }
        self.last_time = Some(position.to_f64());
        self.last_exact_position = Some(position);
        Ok(())
    }
}

impl Animation for Succession {
    composite_common!(deferred);

    fn prepare_interpolation_replay(&mut self) {
        self.replaying = true;
    }

    /// Later members' starting copies do not exist in the segment's begin
    /// snapshot. Restoring that snapshot while retaining an advanced member
    /// index would leave stale inputs, even when every leaf is pure. Timeline
    /// seek therefore uses its existing checkpoint-and-serial-replay route.
    fn effect_signature(&self) -> AnimationSignature {
        AnimationSignature::Unclassified
    }

    /// The Reference's `Succession.begin`: only the first member begins —
    /// the rest begin as the timeline reaches them.
    fn begin(&mut self, stage: &mut Stage) -> Result<(), AnimError> {
        begin_composite(&mut self.state, stage)?;
        self.active = 0;
        self.deferred = None;
        self.playback.clear();
        self.replaying = false;
        self.last_time = None;
        self.last_exact_position = None;
        self.replayable = self.replay_sources_are_static(stage);
        let result = self.begin_member(stage, 0);
        if let Err(error) = &result {
            self.deferred.get_or_insert(error.clone());
        }
        result
    }

    /// Locate the member the timeline is inside, walking (and running) any
    /// members passed on the way, then interpolate it at its window
    /// position.
    fn interpolate(&mut self, stage: &mut Stage, alpha: f64) {
        let error = self.deferred_error();
        if retain_animation_error(stage, &mut self.deferred, error) || self.playback.is_empty() {
            return;
        }
        if let Some(timings) = self.exact_timings.clone() {
            let result = exact_position_from_alpha(&self.state, alpha, &timings).and_then(
                |(position, fps)| self.interpolate_exact_position(stage, &position, fps, &timings),
            );
            if let Err(error) = result {
                self.deferred.get_or_insert(error);
            }
            return;
        }
        let max_end = self.max_frame_end.unwrap_or(self.max_end_time);
        let time = timeline_position(&self.state.config, alpha, max_end);
        self.interpolate_position(stage, time, None);
    }

    fn interpolate_at_frame(&mut self, stage: &mut Stage, frame: f64, fps: u32) {
        let error = self.deferred_error();
        if retain_animation_error(stage, &mut self.deferred, error) {
            return;
        }
        if self.exact_timings.is_some() {
            let result = FramePosition::from_f64(frame)
                .map_err(AnimError::Clock)
                .and_then(|position| self.interpolate_at_position(stage, &position, fps));
            if let Err(error) = result {
                self.deferred.get_or_insert(error);
            }
            return;
        }
        let max_end = self.max_frame_end.unwrap_or(self.max_end_time);
        let time = timeline_frame_position(&self.state, frame, fps, max_end);
        self.interpolate_position(stage, time, Some(fps));
    }

    fn interpolate_at_position(
        &mut self,
        stage: &mut Stage,
        position: &FramePosition,
        fps: u32,
    ) -> Result<(), AnimError> {
        let error = self.deferred_error();
        if retain_animation_error(stage, &mut self.deferred, error) {
            return Err(self.deferred.clone().expect("retained animation error"));
        }
        let Some(timings) = self.exact_timings.clone() else {
            self.interpolate_at_frame(stage, position.to_f64(), fps);
            return self.deferred_error().map_or(Ok(()), Err);
        };
        let position = timings.position(&self.state, position, fps)?;
        self.interpolate_exact_position(stage, &position, fps, &timings)
    }

    /// The Reference's `Succession.update_mobjects`: only the active member
    /// ticks — the others own no live state yet, or no longer do.
    fn update_mobjects(&mut self, stage: &mut Stage, dt: f64) {
        let error = self.deferred_error();
        if !retain_animation_error(stage, &mut self.deferred, error) {
            self.animations[self.active].update_mobjects(stage, dt);
            retain_animation_error(
                stage,
                &mut self.deferred,
                child_error(self.animations[self.active].as_ref()),
            );
        }
    }

    /// Land the timeline on `final_alpha_value` (which walks the remaining
    /// members through `interpolate`), finish the member left active, and
    /// stop the container animating.
    fn finish(&mut self, stage: &mut Stage) {
        let error = self.deferred_error();
        if retain_animation_error(stage, &mut self.deferred, error) {
            self.abort(stage);
            return;
        }
        // A reverse curve may leave the most recently begun member paused
        // behind the current view. Balance that lifetime once before landing
        // on the composition's final member; restoring checkpoints then puts
        // the final view back without repeating any lifecycle callback.
        if self.deferred.is_none()
            && let Some(last) = self.playback.len().checked_sub(1)
            && last != self.active
            && !self.playback[last].finished
        {
            let result = (|| {
                self.restore_member(stage, last)?;
                self.animations[last].prepare_interpolation_replay();
                self.finish_member(stage, last)
            })();
            if let Err(error) = result {
                self.deferred = Some(error);
            }
        }
        let final_alpha = self.state.config.final_alpha_value;
        self.interpolate(stage, final_alpha);
        if self.deferred.is_none()
            && let Err(error) = self.finish_member(stage, self.active)
        {
            self.deferred = Some(error);
        }
        if retain_updater_error(stage, &mut self.deferred) {
            // Failed interpolation or finish must release every remaining
            // lifetime without retrying endpoints or resumed callbacks.
            self.abort(stage);
        }
        stage.set_animating_status(self.state.mobject(), false, true);
    }

    fn abort(&mut self, stage: &mut Stage) {
        let error = self.deferred_error();
        retain_animation_error(stage, &mut self.deferred, error);
        for (animation, playback) in self.animations.iter_mut().zip(&mut self.playback) {
            if playback.finished {
                // Rewinding can restore a finished member's prepared flags,
                // including children hidden from its current visible family.
                // Its callbacks have already balanced once. Reapply only the
                // authentic completed flags, preserving the observed geometry.
                if self.replaying
                    && let Some(completed) = &playback.completed
                    && let Err(error) = completed.restore_lifecycle(stage)
                {
                    retain_animation_error(stage, &mut self.deferred, Some(error));
                }
            } else {
                animation.abort(stage);
                playback.finished = true;
            }
        }
        stage.set_animating_status(self.state.mobject(), false, true);
    }

    /// A member's just-in-time `begin` failure, recorded by name.
    fn deferred_error(&self) -> Option<AnimError> {
        self.deferred
            .clone()
            .or_else(|| self.state.config.rate_func.error())
            .or_else(|| {
                self.animations
                    .iter()
                    .take(self.active + 1)
                    .find_map(|animation| child_error(animation.as_ref()))
            })
    }

    fn has_preparing_rate(&self) -> bool {
        self.state.config.rate_func.is_preparing()
            || self
                .animations
                .iter()
                .any(|animation| animation.has_preparing_rate())
    }
}

// -------------------------------------------------------------- LaggedStart

/// `LaggedStart(*animations)` (composition.py:156): an [`AnimationGroup`] at
/// the Reference's 5 % lag.
///
/// # Errors
/// As [`AnimationGroup::new`].
pub fn lagged_start(
    stage: &mut Stage,
    animations: Vec<Box<dyn Animation>>,
) -> Result<AnimationGroup, AnimError> {
    Ok(
        AnimationGroup::with_lag_ratio(stage, animations, DEFAULT_LAGGED_START_LAG_RATIO)?
            .with_name("LaggedStart"),
    )
}

/// `LaggedStartMap(anim_func, group)` (composition.py:166): build one
/// animation per submobject of `group`, lag them by 5 %, and animate the
/// caller's group itself (`run_time = 2.0`, the Reference's default).
///
/// `anim_func` is the Reference's `anim_func(submob, **kwargs)`; it receives
/// the stage because most constructors need it (a target copy, a path
/// query), and it may fail by name. A childless group is valid: the factory
/// is never called, the caller's group is retained, and the default two-second
/// duration still uses the ordinary animation lifecycle.
///
/// # Errors
/// [`AnimError::StaleHandle`] for a dead `group`, and whatever `anim_func`
/// reports.
pub fn lagged_start_map<F>(
    stage: &mut Stage,
    group: Mob,
    mut anim_func: F,
) -> Result<AnimationGroup, AnimError>
where
    F: FnMut(&mut Stage, Mob) -> Result<Box<dyn Animation>, AnimError>,
{
    let submobjects = stage
        .get(group)
        .map(|entry| entry.submobjects().to_vec())
        .ok_or(AnimError::StaleHandle(group))?;
    let mut animations = Vec::with_capacity(submobjects.len());
    for submob in submobjects {
        animations.push(anim_func(stage, submob)?);
    }
    Ok(AnimationGroup::in_group(
        stage,
        animations,
        DEFAULT_LAGGED_START_LAG_RATIO,
        Some(group),
    )?
    .with_run_time(2.0)
    .with_name("LaggedStartMap"))
}
