//! Rotation animations, ported from the pinned Reference's
//! `animation/rotation.py`: [`Rotating`] restores every member's
//! pointlike data from the starting copy and applies one whole-family
//! rotation at `rate(time_spanned(α))·angle` — an absolute pose per
//! frame, never an increment, which is what makes it pure. [`rotate`]
//! (`Rotate`, rotation.py:57) is its `smooth`/`π`/1 s parameterization
//! about the box center.

use fmn_core::constants::{OUT, PI, TAU};
use fmn_core::rate;
use fmn_core::types::Vec3;
use fmn_mobject::{Mob, Stage};

use crate::animation::{
    AnimConfig, AnimError, AnimState, Animation, AnimationSignature, RateFunc, check_updater_error,
    time_spanned_alpha, validate_begin_state,
};
use crate::composition::AnimationGroup;

/// `Rotating` (rotation.py:17): Reference defaults `angle = TAU`,
/// `axis = OUT`, `run_time = 5`, `rate_func = linear`.
#[derive(Debug, Clone)]
pub struct Rotating {
    pub(crate) state: AnimState,
    pub(crate) angle: f64,
    pub(crate) axis: Vec3,
    pub(crate) about_point: Option<Vec3>,
    pub(crate) about_edge: Option<Vec3>,
    error: Option<AnimError>,
}

impl Rotating {
    /// `Rotating(mobject)` with the Reference defaults.
    #[must_use]
    pub fn new(mobject: Mob) -> Self {
        let config = AnimConfig {
            name: "Rotating".to_owned(),
            run_time: 5.0,
            rate_func: RateFunc::linear(),
            ..AnimConfig::default()
        };
        Self {
            state: AnimState::new(mobject, config),
            angle: TAU,
            axis: OUT,
            about_point: None,
            about_edge: None,
            error: None,
        }
    }

    /// The full rotation angle.
    #[must_use]
    pub fn with_angle(mut self, angle: f64) -> Self {
        self.angle = angle;
        self
    }

    /// The rotation axis.
    #[must_use]
    pub fn with_axis(mut self, axis: Vec3) -> Self {
        self.axis = axis;
        self
    }

    /// Pivot on an explicit point.
    #[must_use]
    pub fn with_about_point(mut self, point: Vec3) -> Self {
        self.about_point = Some(point);
        self
    }

    /// Pivot on the box point toward `edge`.
    #[must_use]
    pub fn with_about_edge(mut self, edge: Vec3) -> Self {
        self.about_edge = Some(edge);
        self
    }

    /// Replace the animation config.
    #[must_use]
    pub fn with_config(mut self, config: AnimConfig) -> Self {
        self.state.config = config;
        self
    }

    fn validate_parameters(&self) -> Result<(), AnimError> {
        if !self.angle.is_finite() {
            return Err(AnimError::InvalidPath("rotation angle must be finite"));
        }
        if self.axis.iter().any(|value| !value.is_finite()) {
            return Err(AnimError::InvalidPath("rotation axis must be finite"));
        }
        if self
            .about_point
            .iter()
            .flatten()
            .any(|value| !value.is_finite())
        {
            return Err(AnimError::InvalidPath("rotation pivot must be finite"));
        }
        if self
            .about_edge
            .iter()
            .flatten()
            .any(|value| !value.is_finite())
        {
            return Err(AnimError::InvalidPath("rotation pivot edge must be finite"));
        }
        Ok(())
    }
}

impl Animation for Rotating {
    fn state(&self) -> &AnimState {
        &self.state
    }

    fn state_mut(&mut self) -> &mut AnimState {
        &mut self.state
    }

    /// Pure: each frame writes the absolute pose
    /// `rotate(start, rate(α)·angle)` — a function of the begin snapshot
    /// and alpha (fmn-dmath trig, per the determinism contract).
    fn effect_signature(&self) -> AnimationSignature {
        AnimationSignature::Pure
    }

    fn freeze_interpolation(&self) -> Option<crate::pure_frame::FrozenAnimation> {
        if self.deferred_error().is_some() {
            return None;
        }
        crate::pure_frame::FrozenAnimation::rotation(self.clone())
    }

    fn validate_begin(&self, stage: &Stage) -> Result<(), AnimError> {
        check_updater_error(stage)?;
        validate_begin_state(&self.state, stage, self.preflight_mobjects())?;
        self.validate_parameters()
    }

    fn setup(&mut self, stage: &mut Stage) -> Result<(), AnimError> {
        self.error = None;
        self.validate_begin(stage)
    }

    /// rotation.py:42 `interpolate_mobject`: restore pointlike data
    /// member-for-member from the start, then one family rotation at
    /// `rate(time_spanned(α))·angle`. Lag never applies (the Reference's
    /// override bypasses the per-submobject pipeline).
    fn interpolate(&mut self, stage: &mut Stage, alpha: f64) {
        if self.deferred_error().is_some() || stage.updater_error().is_some() {
            return;
        }
        let Some(starting) = self.state.starting_mobject() else {
            return;
        };
        let mobject = self.state.mobject();
        for mob in [mobject, starting] {
            if !stage.contains(mob) {
                self.error = Some(AnimError::StaleHandle(mob));
                return;
            }
        }
        let config = &self.state.config;
        let spanned = time_spanned_alpha(alpha, config.run_time, config.time_span);
        if !alpha.is_finite() || !spanned.is_finite() {
            self.error = Some(AnimError::InvalidPath(
                "rotation sample proportion must be finite",
            ));
            return;
        }
        let rated = config.rate_func.eval(spanned);
        // Exact/preparing rates return a finite placeholder on failure.
        // Resolve the rate before restoring any member: otherwise a refused
        // sample replaces the last good pose with the begin-state geometry.
        if let Some(error) = config.rate_func.error() {
            self.error = Some(error);
            return;
        }
        let turn = rated * self.angle;
        if !rated.is_finite() || !turn.is_finite() {
            self.error = Some(AnimError::InvalidPath(
                "rotation rate and resulting angle must be finite",
            ));
            return;
        }
        let family = stage.family(mobject);
        let start_family = stage.family(starting);
        for (&sub, &start) in family.iter().zip(start_family.iter()) {
            stage.match_points(sub, start);
        }
        stage.rotate(mobject, turn, self.axis, self.about_point, self.about_edge);
    }

    fn deferred_error(&self) -> Option<AnimError> {
        self.error
            .clone()
            .or_else(|| self.state.config.rate_func.error())
    }

    fn interpolate_submobject(&mut self, _stage: &mut Stage, _mobs: &[Mob], _sub_alpha: f64) {
        // Unreachable: interpolate is overridden and never zips families.
    }
}

/// `Rotate` (rotation.py:57): `angle = π`, `run_time = 1`, `smooth`,
/// `about_edge = ORIGIN` (the box center).
#[must_use]
pub fn rotate(mobject: Mob, angle: f64) -> Rotating {
    let mut anim = Rotating::new(mobject)
        .with_angle(angle)
        .with_about_edge([0.0, 0.0, 0.0]);
    anim.state.config.name = "Rotate".to_owned();
    anim.state.config.run_time = 1.0;
    anim.state.config.rate_func = RateFunc::smooth();
    anim
}

/// `Rotate` with its every-default surface (`angle = π`).
#[must_use]
pub fn rotate_default(mobject: Mob) -> Rotating {
    rotate(mobject, PI)
}

/// `ClockPassesTime` (drawings.py:323): the clock's hands rotate about the
/// clock's center — the hour hand `hours_passed` twelfths of a turn
/// clockwise (negative angle), the minute hand twelve times that — as one
/// [`AnimationGroup`] over the clock (`group=clock` in the Reference).
/// Reference defaults: `run_time = 5.0`, `hours_passed = 12.0`, linear.
///
/// `clock` is the built `drawings`-style clock family's handle;
/// `hour_hand` and `minute_hand` are its children 1 and 2 (the documented
/// child order). Geometry construction stays in the library tier; this is
/// the wiring.
///
/// # Errors
/// [`AnimError::StaleHandle`] for a dead or foreign `clock`, or
/// [`AnimError::Stage`] for a dead or foreign hand. Refusal leaves the
/// stage unchanged.
pub fn clock_passes_time(
    stage: &mut Stage,
    clock: Mob,
    hour_hand: Mob,
    minute_hand: Mob,
    run_time: f64,
    hours_passed: f64,
) -> Result<AnimationGroup, AnimError> {
    if !stage.contains(clock) {
        return Err(AnimError::StaleHandle(clock));
    }
    stage.try_get(hour_hand)?;
    stage.try_get(minute_hand)?;
    let center = stage.get_center(clock);
    let hour_radians = -hours_passed * 2.0 * PI / 12.0;
    let hour_rot = Box::new(
        Rotating::new(hour_hand)
            .with_angle(hour_radians)
            .with_axis(OUT)
            .with_about_point(center),
    );
    let minute_rot = Box::new(
        Rotating::new(minute_hand)
            .with_angle(12.0 * hour_radians)
            .with_axis(OUT)
            .with_about_point(center),
    );
    let mut group = AnimationGroup::in_group(stage, vec![hour_rot, minute_rot], 0.0, Some(clock))?
        .with_name("ClockPassesTime");
    group.state_mut().config.run_time = run_time;
    group.state_mut().config.rate_func = RateFunc::Catalog(rate::CatalogRate::Linear);
    Ok(group)
}
