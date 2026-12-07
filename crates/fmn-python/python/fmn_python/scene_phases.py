"""Cooperative public Scene phases over the native stepped play lifecycle.

The native controller keeps animation state, the rational clock and recording
in one owner. Authored hooks receive the prepared public animations and can
inspect or edit scene state before/after each phase. Their call to ``super``
advances exactly that native phase; direct helper calls outside play retain
their ordinary Python behavior. Timing, rates, animation options and membership
are prepared before these hooks; configure them before play or in pre_play.
Native leaves retain their native snapshots and do not synthesize Python-only
animation internals such as ``starting_mobject`` on their public proxies.
"""
from __future__ import annotations

from contextlib import nullcontext
from functools import wraps
from inspect import getattr_static
from types import CodeType, FunctionType


_KEY = "_fmn_scene_phase_dispatch"
_PHASES = ("begin_animations", "progress_through_animations", "finish_animations")
_MISSING = object()
_CONFIG = {
    "run_time", "run_time_frames", "rate_func", "lag_ratio", "time_span",
    "remover", "suspend_mobject_updating", "final_alpha_value", "mobject",
    "target_mobject", "animations", "anims_with_timings", "_native_kind",
    "_native_extra_mobjects", "_fmn_frame_timing", "_target_attr",
    "replace_mobject_with_target_in_scene", "path_func", "begin", "finish",
    "interpolate", "update_mobjects", "clean_up_from_scene",
    "_native_params", "_native_target",
}


def _configuration_snapshotter(g):
    """Inspect lowered fields without rerunning authored getters/params.

    Constructor and lowering field names come from the installed library's
    methods. Arbitrary author metadata is not configuration, and Mobjects are
    compared by identity so hooks can change their geometry and style.
    """
    Animation = g["Animation"]
    catalog = {}

    def method_fields(method):
        fields, seen = set(), set()
        while isinstance(method, FunctionType) and id(method) not in seen:
            seen.add(id(method))
            codes = [method.__code__]
            while codes:
                code = codes.pop()
                fields.update(code.co_names)
                fields.update(value for value in code.co_consts
                              if isinstance(value, str) and value.isidentifier())
                codes.extend(value for value in code.co_consts if isinstance(value, CodeType))
            method = vars(method).get("__wrapped__")
        return fields

    for cls in set(value for value in g.values() if isinstance(value, type)):
        if not issubclass(cls, Animation):
            continue
        fields = set(_CONFIG)
        for base in cls.__mro__:
            for name in ("__init__", "_native_params", "_native_target"):
                fields.update(method_fields(vars(base).get(name)))
        catalog[cls] = tuple(sorted(fields))
    ndarray = getattr(g.get("_np"), "ndarray", ())

    def freeze(value, seen):
        kind = type(value)
        if kind in (str, int, bool, bytes, type(None)):
            return id(kind), value
        if kind is float:
            return id(kind), value.hex()
        if kind is ndarray:
            return id(kind), value.shape, value.dtype.str, value.tobytes()
        if kind in (tuple, list, dict, set, frozenset):
            if id(value) in seen:
                return id(kind), id(value)
            seen = seen | {id(value)}
            if kind is dict:
                return id(kind), tuple((freeze(key, seen), freeze(item, seen))
                                       for key, item in value.items())
            if kind in (set, frozenset):
                return id(kind), frozenset(freeze(item, seen) for item in value)
            return id(kind), tuple(freeze(item, seen) for item in value)
        return id(kind), id(value)

    def snapshot(animations):
        result, pending, seen = [], list(reversed(animations)), set()
        while pending:
            animation = pending.pop()
            if id(animation) in seen:
                continue
            seen.add(id(animation))
            cls = type(animation)
            fields = set(next((catalog[base] for base in cls.__mro__ if base in catalog), ()))
            # Authored native parameter methods can introduce additional
            # lowered options. Reading code names executes neither the method
            # nor any descriptor it refers to.
            for base in cls.__mro__:
                if base in catalog:
                    break
                for name in ("_native_params", "_native_target"):
                    fields.update(method_fields(vars(base).get(name)))
            values, remaining = {}, list(fields)
            while remaining:
                name = remaining.pop()
                if name in values:
                    continue
                value = getattr_static(animation, name, _MISSING)
                values[name] = value
                if type(value) is property:
                    # A plain authored property can expose an option backed
                    # by another instance field. Inspect that storage without
                    # invoking the getter. Arbitrary external effects inside
                    # a getter or callable are not replayed or introspected.
                    remaining.extend(method_fields(value.fget) - values.keys())
            result.append((id(animation), tuple(
                (name, freeze(value, set())) for name, value in sorted(values.items())
            )))
            children = getattr_static(animation, "animations", ())
            if type(children) in (tuple, list):
                pending.extend(reversed(children))
            elif type(children) is property:
                for name in method_fields(children.fget):
                    backing = values.get(name)
                    if type(backing) in (tuple, list):
                        pending.extend(child for child in reversed(backing)
                                       if isinstance(child, Animation))
        # Traversal deduplicates aliases, but public root multiplicity/order
        # remains observable even when the last hook changes [a, a] to [a].
        return tuple(id(animation) for animation in animations), tuple(result)

    return snapshot


class _Dispatch:
    def __init__(self, scene, animations, snapshot, clock_type):
        self.scene = scene
        self.animations = list(animations)
        self.identities = tuple(id(animation) for animation in self.animations)
        self.controller = None
        self.phase = None
        self.called = False
        self.failure = None
        self.snapshot = snapshot
        self.configuration = None
        self.clock_type = clock_type
        self.clocks = ()

    def __enter__(self):
        namespace = vars(self.scene)
        if _KEY in namespace:
            raise RuntimeError("cannot nest Scene animation phase dispatch")
        namespace[_KEY] = self
        return self

    def __exit__(self, *exception):
        namespace = vars(self.scene)
        if namespace.get(_KEY) is self:
            del namespace[_KEY]
        self.controller = None
        # Authored hooks may retain the public list. Drop our reference without
        # mutating the object they received.
        self.animations = []
        self.scene = None
        self.failure = None
        self.configuration = None
        self.clocks = ()

    def bind_callbacks(self, callbacks):
        self.clocks = tuple(callback for callback in callbacks
                            if isinstance(callback, self.clock_type))

    def __call__(self, controller):
        if self.controller is not None:
            raise RuntimeError("cannot reenter Scene animation phases")
        self.controller = controller
        try:
            for name in _PHASES:
                self.phase, self.called, self.failure = name, False, None
                self.configuration = self.snapshot(self.animations)
                getattr(self.scene, name)(self.animations)
                if self.failure is not None:
                    raise self.failure
                self.check_configuration()
                if not self.called:
                    # A native animation can own snapshots, suspensions and
                    # an encoder cursor. Silently skipping its phase would
                    # strand those owners or report an unrendered play as done.
                    raise RuntimeError(
                        f"Scene.{name} must call super().{name}(animations) "
                        "exactly once during native playback"
                    )
        finally:
            self.controller = None
            self.phase = None

    def advance(self, name, animations):
        if name != self.phase:
            raise RuntimeError(
                f"cannot run Scene.{name} during Scene.{self.phase}"
            )
        if self.called:
            raise RuntimeError(f"Scene.{name} cannot run more than once in a play")
        if tuple(id(animation) for animation in animations) != self.identities:
            raise ValueError(
                f"Scene.{name} must preserve the prepared animation identities and order"
            )
        self.called = True
        try:
            self.check_configuration()
            result = getattr(self.controller, {
                "begin_animations": "begin",
                "progress_through_animations": "progress",
                "finish_animations": "finish",
            }[name])()
            if name == "begin_animations":
                # Native admission publishes the private clock slot after its
                # callback begins. Remove it before authored after-super code
                # can observe scene membership, including a zero-frame play.
                for clock in self.clocks:
                    clock.hide_slot()
            # Animation callbacks can reach a list retained by a Scene hook.
            # Their legitimate transient changes must not authorize changing
            # the already-executed root membership, especially at finish.
            if tuple(id(animation) for animation in self.animations) != self.identities:
                raise RuntimeError(
                    f"Scene.{name} changed prepared animation membership during native execution; "
                    "set animation membership before play or in pre_play"
                )
            # Python animation lifecycle methods may create targets or derive
            # timing. Only the surrounding Scene hook is constrained by the
            # already-prepared native description.
            self.configuration = self.snapshot(self.animations)
            return result
        except BaseException as error:
            self.failure = error
            raise

    def check_configuration(self):
        if self.snapshot(self.animations) != self.configuration:
            raise RuntimeError(
                f"Scene.{self.phase} changed prepared animation configuration; "
                "set animation timing, rates, options and membership before play "
                "or in pre_play; phase hooks may edit scene and mobject state"
            )


def install_scene_phases(g):
    """Return a play context factory; admission never executes authored getters."""
    Scene = g["Scene"]
    if any(not hasattr(Scene, name) for name in _PHASES):
        # Small protocol fixtures can intentionally omit the public helpers.
        return lambda scene, animations: nullcontext()
    baselines = {}
    snapshot = _configuration_snapshotter(g)

    def wrap(name, original):
        @wraps(original)
        def phase(self, animations):
            dispatch = vars(self).get(_KEY)
            if dispatch is not None and dispatch.controller is not None:
                return dispatch.advance(name, animations)
            return original(self, animations)
        phase.__doc__ = (original.__doc__ or "") + (
            "\nDuring Scene.play, an override must delegate exactly once to super. "
            "Edit animation timing, rates, options and membership before play or "
            "in pre_play; scene and mobject state remain editable in phase hooks. "
            "Native-only leaves retain native snapshots rather than populating "
            "Python-only animation internals such as starting_mobject."
        )
        return phase

    for name in _PHASES:
        setattr(Scene, name, wrap(name, getattr(Scene, name)))
    for name in (*_PHASES, "__getattribute__", "__getattr__"):
        baselines[name] = getattr_static(Scene, name, _MISSING)

    def context(scene, animations):
        own = object.__getattribute__(scene, "__dict__")
        changed = any(
            name in own or getattr_static(type(scene), name, _MISSING) is not baseline
            for name, baseline in baselines.items()
        )
        return (_Dispatch(scene, animations, snapshot,
                          g.get("_fmn_camera_clock_driver_type", ()))
                if changed else nullcontext())

    return context
