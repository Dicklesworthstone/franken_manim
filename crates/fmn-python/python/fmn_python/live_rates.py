"""Evaluate authored animation easing on the callback clock.

Native catalog curves stay native. Authored callables on supported protocols
must not be replaced by a fixed-30-Hz table, especially with lag/time windows
or a caller-selected frame rate. No sampling or frame clock is defined here.
"""
from __future__ import annotations

from functools import wraps
from inspect import getattr_static
from typing import Any


def install_live_rates(native: Any) -> None:
    """Route supported authored rates through existing Python lifecycles."""
    g = vars(native)
    if g.get("_FMN_LIVE_RATES_INSTALLED", False):
        return
    Animation, Transform, Group = g["Animation"], g["Transform"], g["AnimationGroup"]
    Builder, Scene = g["_AnimationBuilder"], g["Scene"]
    previous_requires, previous_play = g["_requires_python_animation"], Scene.play
    previous_defaults = Transform._ensure_runtime_defaults

    def update_rate_info(self, run_time=None, rate_func=None, lag_ratio=None,
                         run_time_frames=None):
        # BN-12: None is the only absent option. In particular, zero duration
        # and zero family lag must mean the same thing on Choreo's native and
        # callback paths. Never ask an authored rate object for its truth value.
        if run_time is not None:
            if run_time_frames is not None:
                raise ValueError("run_time and run_time_frames are mutually exclusive")
            self.run_time = run_time
            self.run_time_frames = None
            self._fmn_derived_run_time = False
        if run_time_frames is not None:
            self.run_time_frames = g["_fmn_validate_frame_count"](run_time_frames)
            self._fmn_derived_run_time = False
        if rate_func is not None:
            self.rate_func = rate_func
        if lag_ratio is not None:
            self.lag_ratio = lag_ratio
        return self

    def get_run_time(self):
        # Native leaves retain None until lowering selects their constructor
        # defaults. Composition must nevertheless be able to query duration
        # before begin, especially when time_span widens that default. Do not
        # call _ensure_runtime_defaults here: an observation must not execute
        # authored setup, construct a target, or consume the native sentinel.
        duration = self.run_time
        frames = getattr(self, "run_time_frames", None)
        fps = getattr(self, "_fmn_timing_fps", None)
        if frames is not None and fps is not None:
            duration = frames / fps
        if duration is None:
            duration = self.max_end_time if isinstance(self, Group) else 1.0
        if self.time_span is not None:
            duration = max(duration, float(self.time_span[1]))
        return duration

    def custom(rate):
        # Identity lookup also accepts callable objects with __hash__ = None;
        # checking a rate must never evaluate it or invoke its equality hook.
        declared = g.get("_PureRateFunction", ())
        return (callable(rate) and not isinstance(rate, declared)
                and all(rate is not known for known in g["_RATE_FUNC_NAMES"])
                and ("_fmn_composed_rate" not in g or g["_fmn_composed_rate"](rate) is None))

    def catalog(rate):
        if not isinstance(rate, str):
            return rate
        for function, name in g["_RATE_FUNC_NAMES"].items():
            if name == rate:
                return function
        raise ValueError("unknown rate function: " + rate)

    def supported(animation):
        if not isinstance(animation, Animation):
            return False
        if not getattr(animation, "_native_kind", None):
            return True
        if isinstance(animation, Transform) and animation._target_attr is not None:
            return True
        # Specialized group kinds (for example ShowCreationThenFadeOut)
        # already use the same complete composition driver. Their native
        # lowering tag is not a statement about callback capability.
        if isinstance(animation, Group):
            return True
        # These families have complete Python lifecycle implementations over
        # native geometry. Their stock catalog rates still take the native
        # path; only authored easing needs the callback clock. In particular,
        # ShowPartial includes creation, uncreation and passing flashes, and
        # DrawBorderThenFill includes Write. Treating these as unsupported
        # silently sampled even a mixed Transform/Write play at 30 Hz.
        # Fades synthesize their endpoints in create_target / starting_mobject
        # rather than storing a _target_attr. That native-lowering sentinel
        # must not hide their complete Transform callback implementation.
        # Admit the concrete families, not bare Fade (which has no target).
        # Indication's classifier sees a stock catalog rate before a play-level
        # override is installed. Admit its completed callback families here so
        # a mixed wiggle/width-flash and Transform play never lowers the peer's
        # authored easing to the bootstrap's interpolated 30-Hz table.
        for name in ("Rotating", "MoveAlongPath", "ShowPartial", "DrawBorderThenFill", "VFadeIn",
                     "FadeIn", "FadeOut", "WiggleOutThenIn", "VShowPassingFlash"):
            cls = g.get(name)
            if cls is not None and isinstance(animation, cls):
                return True
        # Adapters installed before this one already know whether an authored
        # or specialized animation has a callback lifecycle. Honor that
        # decision instead of reverting its play-level rate to a native table.
        return previous_requires(animation)

    def updating(animation):
        # fm-k00v: the Reference's Animation.update_mobjects updates the starting copy and the
        # target, which carry the mobject's updaters, so the updater's motion continues through
        # a Transform-family animation. That holds with suspend_mobject_updating too: begin()
        # copies before it suspends the mobject (measured on 6199a00d). Only the callback
        # lifecycle runs Python updaters on those copies; the native one drops them.
        mobjects = [getattr(animation, "mobject", None)]
        if isinstance(animation, Transform) and animation._target_attr == "target_mobject":
            # Inspect the current explicit endpoint, including updaters added
            # after construction. Do not build deferred targets, evaluate an
            # authored descriptor, or reuse copies from an earlier play. A
            # MoveAlongPath path is not an animation helper updater target.
            target = getattr_static(animation, "target_mobject", None)
            if target is not None and not isinstance(target, g.get("Mobject", ())):
                return True
            mobjects.append(target)
        seen = set()
        for mobject in mobjects:
            if mobject is not None:
                for member in mobject.get_family():
                    if id(member) not in seen:
                        seen.add(id(member))
                        if member.get_updaters():
                            return True
        return False

    def requires(animation):
        # Existing adapters admit deferred recipes and authored descriptors
        # without evaluating them. Preserve that boundary before inspecting
        # the stock protocol's current endpoint families.
        if previous_requires(animation):
            return True
        if supported(animation) and (custom(getattr(animation, "rate_func", None)) or updating(animation)):
            return True
        return False

    @wraps(previous_defaults)
    def defaults(self):
        previous_defaults(self)
        # A catalog spelling can reach a callback because of an authored
        # path or lifecycle hook. The callback needs the catalog callable;
        # the native route still receives the original catalog payload.
        self.rate_func = catalog(self.rate_func)

    @wraps(previous_play)
    def play(self, *proto_animations, **kwargs):
        rate = kwargs.get("rate_func")
        if isinstance(rate, str):
            kwargs = dict(kwargs, rate_func=catalog(rate))
            rate = kwargs["rate_func"]
        animations = []
        for proto in proto_animations:
            animation = g["prepare_animation"](proto) if isinstance(proto, Builder) else proto
            if isinstance(proto, Builder) and not isinstance(animation, Animation):
                raise TypeError("AnimationBuilder.build must return an Animation")
            animations.append(animation)
        live_override = custom(rate)
        overridden = {}
        if rate is not None:
            for animation in animations:
                if not isinstance(animation, Animation):
                    continue
                # An ordinary root curve can itself be the only reason a
                # stock leaf or group requires Python. A catalog or declared
                # pure override makes that old curve inactive before dispatch.
                if (live_override and supported(animation)) or (
                    not live_override and custom(animation.rate_func)
                ):
                    overridden[id(animation)] = animation
        # Determine callback roots without changing authored animations. A
        # malformed/cyclic composition must refuse before an easing override
        # leaks into a later, otherwise valid play of the same animation.
        # Older composition wrappers close over their original classifier.
        # Prepare newly callback-selected groups here with the same root and
        # context helpers, including nested groups and builder-returned groups.
        groups, seen, visiting = [], set(), set()
        stack = [(animation, False) for animation in reversed(animations)]
        while stack:
            animation, leaving = stack.pop()
            if not isinstance(animation, Group):
                continue
            marker = id(animation)
            if leaving:
                visiting.remove(marker)
                seen.add(marker)
                effective_rate = rate if marker in overridden else animation.rate_func
                if supported(animation) and custom(effective_rate):
                    groups.append(animation)
                continue
            if marker in visiting:
                raise ValueError("Animation composition contains a cycle")
            if marker in seen:
                continue
            visiting.add(marker)
            stack.append((animation, True))
            stack.extend((child, False) for child in reversed(animation.animations))
        absent, bound, changed_rates = object(), [], []
        try:
            if overridden:
                # Play-level easing belongs to each top-level timeline, not
                # to its children a second time. Save shared roots once and
                # keep successful play's updated options, as before.
                for animation in overridden.values():
                    changed_rates.append((animation, animation.rate_func))
                    animation.rate_func = rate
                # Native-only siblings use the shared play-level payload. A
                # callback slot receives raw alpha from Choreo and evaluates
                # its own rate once at each actual family sample.
                if live_override and all(id(animation) in overridden for animation in animations):
                    kwargs = dict(kwargs, rate_func=None)
            for group in groups:
                g["_fmn_ensure_composition_root"](group)
                bound.append((group, group.__dict__.get("_composition_scene", absent)))
                group._composition_scene = self
            return previous_play(self, *animations, **kwargs)
        except BaseException as error:
            for group, _ in reversed(bound):
                try:
                    group.abort()
                except BaseException:
                    pass
            for animation, prior_rate in reversed(changed_rates):
                try:
                    animation.rate_func = prior_rate
                except BaseException:
                    # An authored descriptor can itself fail during unwind;
                    # preserve the original play/cancellation exception.
                    try:
                        error.add_note("animation easing restoration failed")
                    except BaseException:
                        pass
            raise
        finally:
            for group, prior in reversed(bound):
                if prior is absent:
                    group.__dict__.pop("_composition_scene", None)
                else:
                    group._composition_scene = prior

    for name, function in (("update_rate_info", update_rate_info),
                           ("get_run_time", get_run_time)):
        function.__name__ = name
        function.__qualname__ = Animation.__qualname__ + "." + name
        function.__module__ = Animation.__module__
        setattr(Animation, name, function)
    Transform._ensure_runtime_defaults = defaults
    g["_requires_python_animation"] = requires
    Scene.play = play
    g["_FMN_LIVE_RATES_INSTALLED"] = True
