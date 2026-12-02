# BN-12 — The Animation contract's typed edges (§9.1)

> **Renumbered from BN-08 on 2026-07-25 (fm-nn8, ADR-0009).** §16.8 assigns
> BN-08 to the de-TeX'd classes (§11.6); this note took that number before the
> de-TeX'd note existed. Nothing outside this file referenced it — the Parity
> Ledger's `BN-08` evidence cells all point at the de-TeX'd natives — so the
> renumbering changed one heading and one filename. Numbers are never reused.

**Status:** Draft (W4, fm-67a; W10, fm-k8e3). Consumed by Choreo's mechanism families
(fm-cye), composition operators (fm-hfe), fmn-python (whose `manimlib`
surface presents these semantics), and the Parity Ledger.

The Animation lifecycle, the constructor surface, `get_sub_alpha`'s lag
formula, and `time_spanned_alpha`'s re-window are kept **exactly** (fixture
corpus: `crates/fmn-anim/fixtures/`, generated from the pinned formulas by
`scripts/gen_anim_fixtures.py`). The edges below diverge
deliberately (D-05) — each replaces an accident of Python with the correct
behavior under the same name.

## 1. `update_rate_info` honors explicit zeros

The Reference (`animation.py`):

```python
def update_rate_info(self, run_time=None, rate_func=None, lag_ratio=None):
    self.run_time = run_time or self.run_time
    self.rate_func = rate_func or self.rate_func
    self.lag_ratio = lag_ratio or self.lag_ratio
```

Python's `or` treats `0`/`0.0` as absent: an explicit `run_time=0` or
`lag_ratio=0` is **silently ignored** (`AnimationGroup` passing
`lag_ratio=0` down cannot actually reset a child's lag). FrankenManim's
`Animation::update_rate_info` takes `Option<f64>`: `None` keeps the current
value, `Some(0.0)` **sets zero**. The truthiness trap is unrepresentable.

**Migration:** code relying on `update_rate_info(run_time=0)` being a no-op
must pass `None` instead; passing zero now means zero.

## 2. A hollow `time_span` is a named error

`time_span=(t, t)` (or `end < start`) reaches
`clip(...) / (end - start)` in the Reference and raises
`ZeroDivisionError` at the first interpolation. Here `begin` refuses it
up front as `AnimError::InvalidTimeSpan { start, end }` — the error names
the values and arrives before any state is touched (no animating-status
mark, no starting copy).

## 3. `prepare_animation`'s rejection is a compile error

The Reference rejects bare bound methods at runtime
(`TypeError: Object ... cannot be converted to an animation`). The typed
form of the same contract: `IntoAnimation` is implemented for `Animation`
types, `AnimBuilder`, and `BuiltAnimate` — nothing else — so the invalid
call does not compile. fmn-python restores the Reference's runtime
`TypeError` at the bridge, where arbitrary Python objects can still arrive.

## 4. Three-dimensional arc paths preserve axial motion

The native `PathFunc::Arc` uses full Rodrigues rotation perpendicular to its
axis and linearly interpolates displacement along that axis. Different axial
coordinates therefore follow a helix with exact start/end values rather than
the old two-term rotation, which could miss its requested endpoint. Finite
nonzero axes are normalized without overflow or underflow; a zero axis still
means OUT. The existing small-angle straight-path threshold is unchanged.

Non-finite arc angles and axes are refused as `AnimError::InvalidPath` before
Transform alignment or snapshot allocation. The affine lift interpolates its
linear columns separately from translation, so a large world origin cannot
round away local shape through translated-basis subtraction.

**Migration:** spatial arc motion with displacement parallel to the axis now
has a linear axial component. Planar arcs keep their circular geometry. Code
must not rely on malformed non-finite arc parameters reaching interpolation.

## 5. A growing animation's anchor is the point it was constructed with

`GrowFromCenter(mob)` stores `point = mob.get_center()`. In the Reference,
`get_center()` returns `self.get_bounding_box()[1]`, a row *view* into the
cached bounding box. `get_bounding_box` refreshes that array in place, so
moving `mob` after constructing the animation also moves its "fixed" anchor,
and the growth starts from wherever the mobject is at play time.
`GrowFromEdge` and `GrowArrow` compute a fresh array and do not alias.
FrankenManim's anchor is a value for all three: the point where the mobject
was when the animation was constructed.

**Migration:** to grow from the play-time center, construct the animation
after moving the mobject, or pass `GrowFromPoint(mob, mob.get_center())`
at that time.

## 6. `Transform` resolves its arc path when it begins

The Reference's `Transform.__init__` calls `init_path_func()`, so
`path_func` is built from the constructor's `path_arc`/`path_arc_axis`, and
assigning `anim.path_arc` later has no effect. FrankenManim leaves
`path_func` as `None` unless one is authored, and resolves `path_arc` and
`path_arc_axis` when the animation begins. A later assignment takes effect.
An authored `path_func`, or an explicit `init_path_func()` call, fixes the
path as before.

**Migration:** code that reads `anim.path_func` right after construction gets
`None` for an arc given only by `path_arc`. Call `anim.init_path_func()`
first if the callable itself is needed.

## 7. Rotating the camera frame turns it by the animation's angle (C-34)

The Reference's `Rotate.interpolate_mobject` resets only the pointlike data
of `family_members_with_points` from the starting copy, then rotates the
mobject by `rate(alpha) * angle` (`rotation.py:42-55`). A `CameraFrame`
keeps its orientation in uniforms, which are never reset, so each sample's
rotation adds to the last, and the result depends on the frame count:
`Rotate(frame, PI/2)` ends at Euler angle π, −3π/4, π/2 or π/4 for run times
of 1/30, 1/15, 0.5 and 1 s. Mobjects with points rotate correctly in the
Reference.

FrankenManim rotates the frame on the camera track from its starting pose,
so it ends at the animation's angle at any frame rate.

Locked by `frame_rotation_ends_at_its_angle_whatever_the_frame_count` in
`crates/fmn-python/tests/camera_motion.py` (fm-k8e3).

**Migration:** none needed for scenes that meant the angle they wrote. A scene
tuned to the Reference's accumulated result rotates by its written angle.

## 8. `Transform.update_config` applies its arguments

The Reference (`transform.py:95`):

```python
def update_config(self, **kwargs) -> None:
    Animation.update_config(self, **kwargs)
    if "path_arc" in kwargs:
        self.path_func = path_along_arc(
            kwargs["path_arc"],
            kwargs.get("path_arc_axis", OUT)
        )
```

At the pin `Animation` has no `update_config`, so every call raises `AttributeError`.

FrankenManim does what the method body is written to do:
- each keyword becomes an attribute;
- a `path_arc` rebuilds `path_func` as `path_along_arc(path_arc, path_arc_axis or OUT)`, so `path_func` and the arc that native playback follows agree;
- a `path_arc_axis` on its own changes only the axis.

Evidence: `crates/fmn-python/tests/test_ledger_witnesses_animation.py` (`test_transform_update_config`), fm-6u1g.

## Complete native method transforms

Native `.animate` recordings use the same Transform implementation as explicit
transforms: family/record alignment, `path_arc` and `path_arc_axis`, matching
field locks, tracker/uniform interpolation, and host-view materialization.
The former staging refusals `PathArcUnsupported` and `UnalignedFamilies` remain
as enum variants for source compatibility, but the method carrier no longer
emits them. A diverged target is aligned privately rather than mutated.

### Native `wag` rejects undefined deformation inputs

The Rust APIs `Stage::wag(mob, direction, axis, wag_factor)` and
`mob.animate().wag(direction, axis, wag_factor)` use the Reference's
member-local normalized axis projection, with deterministic exponentiation.
They validate the entire family before publishing point changes. Non-finite
arguments or projections, zero projection extent, negative powers at the
normalized zero endpoint, and results outside finite f32 storage return
`StageError::InvalidWag`; the builder carries this as `AnimateError::Wag`
without allocating a target in the live stage. Empty families remain
unchanged, and exponent zero translates every point of a nondegenerate
member by `direction`. **Migration:** choose an axis with nonzero extent for
every point-bearing member, omit degenerate members explicitly, or handle the
typed refusal. These admission rules apply to the Rust API only; the Python
portal's `Mobject.wag` behavior is unchanged. Evidence:
`fmn-mobject/tests/positional.rs`, `fmn-mobject/tests/animate_builder.rs`, and
`fmn-anim/tests/method_transform.rs`.

## Complete one-by-one reveals and balanced hidden lifetimes

`ShowSubmobjectsOneByOne` now selects child `ceil(alpha * n) - 1` for
positive indices clamped to `1..=n`; index zero is the empty initial frame.
The pinned Reference clips the index to `n - 1` before subtracting one,
which makes the last child unreachable and every one-child group invisible.
This off-by-one is corrected rather than reproduced. Migration: a scene
that intentionally stopped on the penultimate child should use an explicit
final alpha such as `(n - 1) / n`, or omit that last child from its input.

Subset, word, letter, and one-by-one reveals release animation flags and any
animation-owned updater suspension over the family captured at begin,
even when the final alpha hides some descendants. This repairs permanently
paused objects when authors re-add hidden members later. The final visible
family receives its usual single resume-updater pass. Hidden members receive
no synthetic updater call; abort neither advances to the final alpha nor
executes updaters. A family already suspended before begin remains suspended.

Evidence: `fmn-anim/tests/reveal_lifecycle.rs` and the real public scene path
in `fmn/tests/reveal_lifecycle.rs`, plus the existing native/serial PNG
comparisons for all subset reveal parameterizations.

## Collapsed wave domains

`ApplyWave` assigns the midpoint phase to a family with zero horizontal
width. A vertical curve or point-sized family receives one simultaneous
finite pulse instead of NaN coordinates from division by zero. Nonzero-width
wave formulas and construction-time bounds are unchanged. This does not
change the animation's native-dispatch eligibility or callback contract.
Evidence: `fmn-anim/tests/wave_domains.rs`.

## Broadcast options control playback

`broadcast` now constructs its interval table with the supplied lag ratio.
Previously it built a 5-percent `LaggedStart` table and changed only the
reported config afterward, so the requested delays never reached playback.
A true `remover` option is applied to the supplied animation members, because
AnimationGroup cleanup is member-owned. False preserves each member's own
removal policy. Group cleanup semantics themselves are unchanged.
Evidence: `fmn-anim/tests/broadcast_timing.rs` checks both the analytical
intervals and actual intermediate positions for unequal member durations,
plus scene membership after completion.

## Partial reveals preserve contour breaks

The native partial-path operation treats a shared-anchor subpath break as
a move between contours. When a reveal or flash window begins or ends inside
that move's curve-index interval, the move retains its original anchors and
break handle. A window wholly inside the move contains only collapsed,
non-drawable contours.

Previously, restricting the move as if it were a drawable quadratic could
create a connecting stroke across the gap, or replace its endpoint with a
point that belonged to neither contour. This affected native ShowCreation,
Uncreate, Write, ShowPassingFlash, and graph flow on compound paths.

The original point count, curve-index timing, and joint-angle flank indices
are preserved. Drawable quadratics use the same restriction arithmetic,
including curves with tiny initial tangents, end-coincident handles, and
null curves. This does not reallocate time by arc length or by contour.

**Migration:** no change is needed for disconnected paths. If a scene needs
a visible connector, author it as a drawable segment instead of depending
on interpolation of a move marker.

Regression coverage: `fmn-geom/src/quadpath.rs` checks analytical clipped
coordinates and unchanged drawable-curve bits; `fmn-anim/tests/creation.rs`
checks live reveals, reverse seeks, and flash teardown; the registered
`lifecycle.partial_reveal_contours.v1` scenario compares certified frames
with independently authored geometry at one, four, and sixteen threads.

## Explicit builder options apply to method overrides

The pinned Reference's `_AnimationBuilder.build` immediately returns the
animation from an `override_animate` factory. It never applies `anim_args`, so
`mob.animate(run_time=2, rate_func=linear).custom_method()` silently keeps the
factory's duration and easing. FrankenManim deliberately corrects this: explicit
builder options configure that same returned animation. This agrees with the
native `MethodOverride` precedence for duration, easing, lag, and time windows.

The factory receives the method arguments as before and runs once, when the
method is recorded. Building keeps the returned object's identity, subclass,
target, custom fields, and lifecycle methods. It does not replay `__init__`.
An empty option dictionary leaves the product entirely unchanged; omitted
options preserve factory defaults. For timing arguments, `None` is absent and
zero is an explicit value, as with `update_rate_info`.

Timing changes use the product's public `update_rate_info` hook. Exact
`run_time_frames` retain their units until Choreo binds the scene frame rate;
explicit seconds clear a previous frame duration. Both units cannot be supplied
together. A returned composition retains its members and group object, and an
explicit duration disables derived duration. Changing lag refreshes a stock
interval table and its derived duration before that group is nested in another
composition. An authored interval table or a timing hook's replacement table
keeps its own schedule.

Explicit `time_span`, `final_alpha_value`, `suspend_mobject_updating`, `remover`,
and `name` also take effect. Path options are accepted for returned Transforms
and use their existing `update_config` surface; catalog arc callables retain
their native arc metadata, and authored path callables retain callback dispatch.
Path options on a different animation mechanism and unknown options are refused
instead of being ignored. Unsupported options, conflicting duration units, and
malformed numeric arguments fail before configuration changes the product.
An authored configuration hook still owns its own mutations and exceptions.

Raster transitions use this same contract instead of reinitializing their base
Animation. Rebuilding an active raster transition still refuses before changing
its native material plan or animation options. An active composition is likewise
protected from builder reconfiguration. Later `Scene.play` options keep their
existing precedence over builder options.

**Migration:** code which relied on ignored builder options should omit them or
pass them to the factory through its own method arguments. Factories can retain
special defaults simply by leaving the corresponding builder option unspecified.

Evidence: actual production definitions and timing setters in
`fmn-python/tests/test_animation_builder_playback.py`; real native geometry,
exact frame counts, nested compositions, and lifecycle results in
`fmn-python/tests/builder_playback.py`; native raster plans and pixels in
`fmn-python/tests/raster_animation.py`.

## Transform target updaters keep fields live

Python Transform admission checks both the source family and the current
explicit target family for Python updaters. A target-only updater requires the
Python lifecycle even when the source has no updater or its updating is
suspended. Updaters added after animation construction are included. Admission
does not run deferred target recipes or authored endpoint descriptors, and it
does not inspect helper copies left over from an earlier play. A path supplied
to MoveAlongPath is not an animation-owned updater target.

Automatic matching-data locks are safe only when the interpolation endpoints
remain static. Transform therefore skips those locks when its source, starting
copy, original target, or aligned target copy has updaters. This deliberately
corrects the pinned Reference's source-only check: initially equal points or
style fields must remain able to change as a target updater runs. Existing
explicit user locks remain respected, and static Transforms retain matching-data
locking.

Begin-time equality is also revalidated during interpolation. A later write
through a live record or NumPy view can change an endpoint without advancing its
native field revision. Changes to the displayed source, or identical changes to
both endpoints, must likewise invalidate the original copy-elision proof.
Transform distinguishes the matching locks it installed from explicit user
locks, including a later explicit `lock_data` declaration. Only the automatic
locks can be bypassed or released when their equality proof stops holding.
Point-free groups apply the same rule to their stored style defaults.

Independent native mobject copies discard inherited automatic locks while
retaining explicit locks. Frozen frame snapshots retain automatic locks for
their owning Transform, which revalidates their equality before interpolation.
Generic interpolation cannot assume that another animation's automatic locks
are still valid. A new Transform releases inherited automatic assumptions before
its initial sample, while explicit locks established before or after begin
remain authoritative.

Automatic matching locks are transient and are omitted from durable native
records; explicit user locks remain serialized. In-memory continuations and
Succession rewinds revalidate recovered automatic masks against the current
source and endpoints. Durable restores have no automatic mask to trust and
interpolate those fields normally, without changing the existing wire format.
Prepared surface-grid updates preserve the destination's current lock policy,
including an explicit request made after preparation and before schema promotion.

The Python lifecycle also revalidates its constant-column optimization. If a
live edit changes a nonfirst row, interpolation uses the current rows instead
of broadcasting an obsolete first-row value across the whole field. Numeric
uniforms follow the same automatic-versus-explicit locking distinction.

An authored Python path is not assumed constant when its endpoints are equal.
It receives every point row even if those rows initially match, and replacing
the path after `begin` invalidates automatic point locks and broadcasts. A new
Transform releases inherited automatic assumptions before its initial sample,
so a copy made during another animation can follow its own closed path without
altering the original source's explicit locks or optimization state.

Native Transform uses the same updater-aware locking rule. Its updater
inventory includes the starting copy, authored target, and aligned target copy
in that order, with repeated handles removed and the displayed source left to
the scene updater step. Alignment or placement baking can create a distinct
target copy; the original target still receives its updater tick. Interpolation
continues to use only the source, starting copy, and aligned target copy.
ApplyMethod and `.animate()` method animations preserve this updater inventory.

**Migration:** scene source code needs no changes. Target-only Python callbacks
run during playback and their geometry and style changes reach interpolation.
Re-record prepared native continuations captured by older builds to enable the
new ownership rules: older documents do not distinguish automatic and explicit
locks, so their recorded lock semantics remain unchanged when decoded.

Evidence: `fmn-python/tests/test_live_rate_routing.py` checks endpoint admission,
late-added descendant updaters, and deferred/authored lifecycle boundaries;
`scripts/test_python_transform_paths.py` checks initially equal geometry and
style, starting-copy updaters, and explicit locks. The installed-extension
`fmn-python/tests/live_rates.py` acceptance suite also covers exact frame samples
at 24 and 60 FPS, nested compositions, failure cleanup, and a subsequent native
retry.

Native coverage in `fmn-anim/tests/transform.rs` exercises root and descendant
updaters, initially equal points and fill color, both source suspension modes,
distinct aligned or baked targets, self-target aliases, ApplyMethod, and method
builders. The registered `lifecycle.transform_target_updaters.v1` scenario checks
real Scene captures against independently positioned and styled geometry and
certified rendered frames.

The `lifecycle.transform_foreign_target_writes.v1` scenario attaches a writable
view from a separate scene updater after animation admission. It checks both
geometry and opacity against an independent per-frame oracle and certified
renders, including the required ordering of interpolation before scene
updaters. The Python transform-path protocol tests cover late target and source
writes, equal-but-changed endpoints, point-free defaults, changed nonfirst rows,
and explicit locks established before or after `begin`.

## Callback failures do not skip playback cleanup

Drawable and camera callback drivers release framework state even when an
authored animation's `abort` hook raises. They independently attempt to clear
animation status, unlock Transform data, and resume suspension acquired by the
current playback. A failure in one release does not skip the remaining releases.
Resuming during abort does not run a synthetic updater tick.

The drivers record suspension before `begin` rather than trusting a flag left
over from an earlier execution. An object already suspended before playback
stays suspended, including when `begin` fails before initializing that flag.
An authored abort hook runs at most once per execution, even when multiple
nested owners unwind the same leaf. A successful later `begin` starts a fresh
execution.

Direct abort callers receive the first cleanup exception unchanged; a play
already unwinding preserves its original playback exception. Additional cleanup
failures can annotate that first exception without replacing it.

**Migration:** custom abort hooks can still release their own resources. The
framework now completes its independent cleanup afterward, so hooks need not
duplicate the stock Transform cleanup to keep an object usable after failure.

Evidence: `fmn-python/tests/test_camera_choreography_protocol.py` covers drawable
and camera leaves, raising hooks and cleanup methods, pre-existing suspension,
nested mixed playback, exception identity, repeated abort, and successful retry.

## Scene playback from older Manim projects

Scenes imported from `manimlib.imports` support the historical
`self.play(mobject.method, argument)` syntax. This works on `Scene`,
`ThreeDScene`, `InteractiveScene`, and `MovingCameraScene`. A project's shared
imports module can select the historical scene base for its older scenes.
The portal also exposes `MovingCameraScene` at `manimlib.scene.moving_camera_scene`.

```python
from manimlib.imports import MovingCameraScene, RIGHT, Square

class FollowSquare(MovingCameraScene):
    def construct(self):
        self.add(Square().shift(RIGHT))
        self.play(self.camera_frame.shift, RIGHT, self.camera_frame.scale, 0.5)
```

`setup()` assigns the scene's live camera frame to `self.camera_frame`.
Subclasses that override `setup()` can call `super().setup()` before using
that attribute. Consecutive method calls on one object edit one animation
target. A trailing dictionary supplies keyword arguments to the preceding
method. Explicit animations and `.animate` builders can share the same play.
Projects whose shared helper imports from the modern `manimlib` root can add
`from manimlib.imports import MovingCameraScene` there for their older scenes.
