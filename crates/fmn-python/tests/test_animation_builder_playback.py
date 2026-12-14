"""Production builder definitions and wheel normalization, without native kernels."""
import ast
import copy
import importlib.util
import math
import pathlib
import types
import sys
from unittest.mock import patch
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("fmn_playback_under_test", ROOT / "python/fmn_python/playback.py")
playback = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(playback)
SEMANTICS_SPEC = importlib.util.spec_from_file_location(
    "builder_animation_semantics", ROOT / "python/manimlib/_animation_semantics.py")
semantics = importlib.util.module_from_spec(SEMANTICS_SPEC)
SEMANTICS_SPEC.loader.exec_module(semantics)


def environment():
    native = types.ModuleType("manimlib.native_playback_fixture")
    g = vars(native)
    class Mobject:
        def __init__(self, x=0):
            self.x, self.target, self.saved_state = x, None, None
        def copy(self):
            result = copy.copy(self)
            result.target = result.saved_state = None
            return result
        def generate_target(self):
            self.target = self.copy()
            return self.target
        def shift(self, value):
            self.x += value
            return self
    class Animation:
        _native_kind = None
        def __init__(self, mobject, **kwargs):
            self.mobject = mobject
            self.final_alpha_value = kwargs.pop("final_alpha_value", 1.0)
            self.remover = kwargs.pop("remover", False)
            self.run_time = kwargs.pop("run_time", None)
            self.rate_func = kwargs.pop("rate_func", None)
            self.lag_ratio = kwargs.pop("lag_ratio", None)
            self.suspend_mobject_updating = kwargs.pop("suspend_mobject_updating", False)
            self.time_span = kwargs.pop("time_span", None)
            self.name = kwargs.pop("name", "")
            self.run_time_frames = kwargs.pop("run_time_frames", None)
            if kwargs:
                raise TypeError("unknown animation options: " + ", ".join(kwargs))
    class NativeAnimation(Animation):
        _target_attr = None
    class Transform(NativeAnimation):
        _native_kind = "transform"
        _target_attr = "target_mobject"
        def __init__(self, mobject, target_mobject=None, path_func=None, path_arc=0., path_arc_axis=None, **kwargs):
            super().__init__(mobject, **kwargs)
            self.target_mobject, self.path_func = target_mobject, path_func
            self.path_arc, self.path_arc_axis = path_arc, path_arc_axis
    class Scene:
        def __init__(self):
            self.calls, self.routes = [], []
        def play(self, *animations, **kwargs):
            self.calls.append((animations, kwargs))
            self.routes.append([g["_requires_python_animation"](a) for a in animations if isinstance(a, Animation)])
            return self.calls[-1]
    def requires(animation):
        return not getattr(animation, "_native_kind", None) or bool(getattr(animation, "path_func", None))
    def refuse(where, values):
        if any(active for _, active in values):
            raise NotImplementedError(where + " unsupported path_func")
    def linear(alpha):
        return alpha
    g.update(_NativeAnimation=NativeAnimation, _OUT=(0., 0., 1.), _vec3=tuple,
             _refuse_unrouted=refuse, Mobject=Mobject, Animation=Animation, Transform=Transform, Scene=Scene,
             _requires_python_animation=requires,
             _math=math, _RATE_FUNC_NAMES={linear: "linear"},
             _fmn_validate_frame_count=semantics._validate_frame_count)
    # Execute the installed timing mutation hooks, not a second implementation
    # in this protocol fixture. Native clock/render acceptance lives separately.
    for filename, owner, function in (
        ("manimlib/_animation_semantics.py", "install", "animation_setattr"),
        ("fmn_python/live_rates.py", "install_live_rates", "update_rate_info"),
    ):
        source = ROOT / "python" / filename
        definition = next(node for node in ast.parse(source.read_text()).body
                          if isinstance(node, ast.FunctionDef) and node.name == owner)
        node = next(node for node in definition.body
                    if isinstance(node, ast.FunctionDef) and node.name == function)
        namespace = {"g": g, "_validate_frame_count": semantics._validate_frame_count}
        exec(compile(ast.Module(body=[node], type_ignores=[]), str(source), "exec"), namespace)
        setattr(Animation, "__setattr__" if function == "animation_setattr" else function,
                namespace[function])
    names = {"_AnimationBuilder", "MoveToTarget", "_MethodAnimation", "prepare_animation", "override_animate", "Restore"}
    path = ROOT / "python/manimlib_bootstrap.py"
    tree = ast.parse(path.read_text())
    nodes = [node for node in tree.body if isinstance(node, (ast.ClassDef, ast.FunctionDef)) and node.name in names]
    if {node.name for node in nodes} != names:
        raise AssertionError("production builder definitions are missing")
    exec(compile(ast.Module(body=nodes, type_ignores=[]), str(path), "exec"), g)
    return native


class BuilderPlaybackTests(unittest.TestCase):
    def setUp(self):
        self.native = environment()
        self.g = vars(self.native)
        self.original = self.native.Scene.play
        self.previous_requires = self.g["_requires_python_animation"]
        playback.install_scene_playback(self.native)
        # This fixture exercises the builder boundary, without installing the
        # separately tested composition subsystem or its native interval kernel.
        self.g["AnimationGroup"] = type("AnimationGroup", (self.native.Animation,), {})
        self.scene, self.mob = self.native.Scene(), self.native.Mobject()
    def builder(self, **kwargs):
        return self.native._AnimationBuilder(self.mob)(**kwargs).shift(4)

    def prepared_override(self):
        # The extension protocol carries an opaque, frozen resource. This
        # fixture does not model image interpolation or native publication.
        state = types.SimpleNamespace(
            products=[], sources=[], attempts=[], applications=[],
            active_error=RuntimeError("active prepared animation"),
        )

        def set_material(source, payload):
            raise AssertionError("the opted-in override must prepare its own input")

        @self.native.override_animate(set_material)
        def prepare(source, payload):
            state.sources.append(source)
            product = self.native.Animation(source, run_time=7, suspend_mobject_updating=True)
            product.prepared_resource = bytes(payload)
            product.active = False
            state.products.append(product)
            return product

        def apply(product, target):
            state.attempts.append((product, target))
            if product.active:
                raise state.active_error
            target.material = product.prepared_resource
            state.applications.append((product, target))

        prepare._fmn_apply_to_target = apply
        prepare._fmn_method_animation_defaults = {"suspend_mobject_updating": True}
        self.native.Mobject.set_material = set_material
        self.mob.material = b"red"
        return state

    def test_prepared_override_keeps_identity_until_target_method_is_called(self):
        state = self.prepared_override()
        rate = lambda alpha: alpha * alpha
        builder = self.native._AnimationBuilder(self.mob)(
            run_time=2, rate_func=rate, lag_ratio=.2, time_span=(.25, .75),
            final_alpha_value=.5, remover=True, suspend_mobject_updating=False,
            name="material and motion",
        ).set_material(bytearray(b"blue"))
        owned, = state.products
        self.assertIs(builder.build(), owned)
        self.assertIs(builder.build(), owned)
        self.assertEqual(state.sources, [self.mob])
        self.assertEqual(state.applications, [])

        shift = builder.shift
        self.assertIs(builder.overridden_animation, owned)
        self.assertEqual(state.applications, [])
        self.assertEqual((self.mob.x, self.mob.material), (0, b"red"))
        self.assertEqual((self.mob.target.x, self.mob.target.material), (0, b"red"))
        shift(4)
        animation = self.scene.play(builder)[0][0]
        self.assertIsInstance(animation, self.native._MethodAnimation)
        self.assertIsNot(animation, owned)
        self.assertIs(animation.mobject, self.mob)
        self.assertIs(animation.target_mobject, self.mob.target)
        self.assertEqual((self.mob.x, self.mob.material), (0, b"red"))
        self.assertEqual((self.mob.target.x, self.mob.target.material), (4, b"blue"))
        self.assertEqual(state.applications, [(owned, self.mob.target)])
        self.assertEqual(len(state.products), 1)
        self.assertEqual((animation.run_time, animation.lag_ratio), (2, .2))
        self.assertIs(animation.rate_func, rate)
        self.assertEqual(animation.time_span, (.25, .75))
        self.assertEqual((animation.final_alpha_value, animation.remover), (.5, True))
        self.assertFalse(animation.suspend_mobject_updating)
        self.assertEqual(animation.name, "material and motion")

    def test_prepared_override_after_geometry_uses_source_factory_and_target_defaults(self):
        state = self.prepared_override()
        builder = self.native._AnimationBuilder(self.mob).shift(4).set_material(b"blue")
        owned, = state.products
        self.assertIs(owned.mobject, self.mob)
        self.assertEqual(state.sources, [self.mob])
        self.assertEqual(state.applications, [(owned, self.mob.target)])
        self.assertEqual((self.mob.x, self.mob.material), (0, b"red"))
        self.assertEqual((self.mob.target.x, self.mob.target.material), (4, b"blue"))
        rate = lambda alpha: alpha
        builder.set_anim_args(run_time_frames=3, rate_func=rate, path_arc=.7)
        animation = self.scene.play(builder)[0][0]
        self.assertIsInstance(animation, self.native._MethodAnimation)
        self.assertIs(animation.target_mobject, self.mob.target)
        self.assertEqual(animation.run_time_frames, 3)
        self.assertIs(animation.rate_func, rate)
        self.assertEqual(animation.path_arc, .7)
        self.assertTrue(animation.suspend_mobject_updating)
        self.assertEqual((owned.run_time, owned.run_time_frames), (7, None))
        self.assertEqual(len(state.products), 1)

    def test_prepared_inputs_freeze_once_and_later_setters_replace_only_the_resource(self):
        state = self.prepared_override()
        first, last = bytearray(b"one"), bytearray(b"two")
        builder = self.native._AnimationBuilder(self.mob).set_material(first)
        first[:] = b"bad"
        builder.shift(4)
        self.assertEqual(self.mob.target.material, b"one")
        builder.set_material(last)
        last[:] = b"bad"
        builder.shift(2)
        animation = self.scene.play(builder)[0][0]
        self.assertEqual((self.mob.x, self.mob.material), (0, b"red"))
        self.assertEqual((animation.target_mobject.x, animation.target_mobject.material), (6, b"two"))
        self.assertEqual([product.prepared_resource for product in state.products], [b"one", b"two"])
        self.assertEqual(state.sources, [self.mob, self.mob])
        self.assertEqual(state.applications, [(product, self.mob.target) for product in state.products])
        self.assertEqual(len(animation.methods), 4)
        self.assertIs(builder.build().target_mobject, animation.target_mobject)
        self.assertEqual(len(state.products), 2)
        self.assertEqual(len(state.applications), 2)

    def test_failed_active_promotion_preserves_pending_override_and_target(self):
        state = self.prepared_override()
        builder = self.native._AnimationBuilder(self.mob).set_material(b"blue")
        owned = builder.build()
        owned.active = True
        target = self.mob.target
        with self.assertRaises(RuntimeError) as raised:
            builder.shift(4)
        self.assertIs(raised.exception, state.active_error)
        self.assertIs(builder.overridden_animation, owned)
        self.assertIs(builder.build(), owned)
        self.assertIs(self.mob.target, target)
        self.assertEqual((target.x, target.material), (0, b"red"))
        self.assertEqual((self.mob.x, self.mob.material), (0, b"red"))
        self.assertEqual(owned.prepared_resource, b"blue")
        self.assertEqual(len(state.products), 1)
        self.assertEqual(state.applications, [])

        owned.active = False
        builder.shift(4)
        animation = self.scene.play(builder)[0][0]
        self.assertIsInstance(animation, self.native._MethodAnimation)
        self.assertEqual((target.x, target.material), (4, b"blue"))
        self.assertEqual(len(state.products), 1)
        self.assertEqual(state.applications, [(owned, target)])
        self.assertEqual(len(state.attempts), 2)

    def test_production_builder_builds_method_animation(self):
        builder = self.builder(time_span=(.2, .8), suspend_mobject_updating=True, name="move")
        result = self.scene.play(builder)
        animation = result[0][0]
        self.assertIsInstance(animation, self.native._MethodAnimation)
        self.assertIs(animation.mobject, self.mob)
        self.assertIs(animation.target_mobject, self.mob.target)
        self.assertEqual(animation.target_mobject.x, 4)
        self.assertEqual(animation.time_span, (.2, .8))
        self.assertTrue(animation.suspend_mobject_updating)
        self.assertEqual(animation.name, "move")
        self.assertEqual(len(animation.methods), 1)
    def test_custom_path_and_axis_are_not_filtered(self):
        path = lambda a, b, t: a
        axis = object()
        animation = self.scene.play(self.builder(path_func=path, path_arc=.7, path_arc_axis=axis))[0][0]
        self.assertIs(animation.path_func, path)
        self.assertIs(animation.path_arc_axis, axis)
        self.assertEqual(animation.path_arc, .7)
        self.assertEqual(self.scene.routes, [[True]])
    def test_timing_and_play_overrides_stay_on_their_own_objects(self):
        rate, override = lambda t: t, lambda t: t * t
        result = self.scene.play(self.builder(run_time=2, rate_func=rate, lag_ratio=.2),
                                 run_time=3, rate_func=override, lag_ratio=0.)
        animation, = result[0]
        self.assertEqual(animation.run_time, 2)
        self.assertIs(animation.rate_func, rate)
        self.assertEqual(animation.lag_ratio, .2)
        self.assertEqual(result[1], {"run_time": 3, "rate_func": override, "lag_ratio": 0.})
    def test_default_builder_retains_native_route(self):
        self.scene.play(self.builder())
        self.assertEqual(self.scene.routes, [[False]])
    def test_nondefault_final_alpha_uses_shared_transform_callback(self):
        for alpha in (0., .5, -1., 2.):
            self.scene.play(self.builder(final_alpha_value=alpha))
            self.assertEqual(self.scene.routes[-1], [True])
            self.assertEqual(self.scene.calls[-1][0][0].final_alpha_value, alpha)
    def test_remover_uses_shared_transform_cleanup(self):
        self.scene.play(self.builder(remover=True))
        self.assertEqual(self.scene.routes, [[True]])
    def test_explicit_transform_endpoint_options_are_also_honored(self):
        animation = self.native.Transform(self.mob, final_alpha_value=.25)
        self.scene.play(animation)
        self.assertIs(self.scene.calls[0][0][0], animation)
        self.assertEqual(self.scene.routes, [[True]])
    def test_native_replacement_endpoint_options_use_python_protocol(self):
        animation = self.native.Transform(self.mob, remover=True)
        for kind in ("replacement_transform", "transform_from_copy"):
            animation._native_kind = kind
            self.assertTrue(self.g["_requires_python_animation"](animation))
    def test_specialized_native_final_alpha_defaults_are_not_reinterpreted(self):
        for kind in ("fade_out", "v_fade_out", "grow_from_center", "indicate"):
            animation = self.native.Transform(self.mob, final_alpha_value=0.)
            animation._native_kind = kind
            self.assertFalse(self.g["_requires_python_animation"](animation))
    def test_plain_python_animation_retains_original_decision(self):
        animation = self.native.Animation(self.mob)
        self.scene.play(animation)
        self.assertEqual(self.scene.routes, [[True]])
    def test_explicit_animation_is_not_prepared_again(self):
        animation = self.native.Animation(self.mob)
        def fail(proto):
            raise AssertionError("an explicit animation was rebuilt")
        self.g["prepare_animation"] = fail
        self.scene.play(animation)
        self.assertIs(self.scene.calls[0][0][0], animation)
    def test_build_override_is_invoked_once_and_product_identity_survives(self):
        product = self.native.Animation(self.mob)
        seen = []
        class Builder(self.native._AnimationBuilder):
            def build(self):
                seen.append(self)
                return product
        builder = Builder(self.mob)
        self.scene.play(builder)
        self.assertEqual(seen, [builder])
        self.assertIs(self.scene.calls[0][0][0], product)
    def test_left_to_right_build_order(self):
        seen = []
        parent, Animation, mob = self.native._AnimationBuilder, self.native.Animation, self.mob
        class Builder(parent):
            def __init__(self, name):
                super().__init__(mob)
                self.label = name
            def build(self):
                seen.append(self.label)
                return Animation(mob)
        self.scene.play(Builder("first"), Builder("second"))
        self.assertEqual(seen, ["first", "second"])
    def test_authored_prepare_hook_is_used(self):
        original = self.g["prepare_animation"]
        seen = []
        def prepare(proto):
            seen.append(proto)
            return original(proto)
        self.g["prepare_animation"] = prepare
        builder = self.builder()
        self.scene.play(builder)
        self.assertEqual(seen, [builder])
    def test_build_exception_prevents_play_and_keeps_exception_identity(self):
        error = RuntimeError("build")
        class Builder(self.native._AnimationBuilder):
            def build(self):
                raise error
        with self.assertRaises(RuntimeError) as raised:
            self.scene.play(Builder(self.mob))
        self.assertIs(raised.exception, error)
        self.assertEqual(self.scene.calls, [])
    def test_invalid_builder_product_fails_before_play(self):
        class Builder(self.native._AnimationBuilder):
            def build(self):
                return object()
        with self.assertRaisesRegex(TypeError, "must return an Animation"):
            self.scene.play(Builder(self.mob))
        self.assertEqual(self.scene.calls, [])
    def test_invalid_constructor_option_is_not_silently_discarded(self):
        with self.assertRaises((TypeError, NotImplementedError)):
            self.scene.play(self.builder(unsupported=7))
        self.assertEqual(self.scene.calls, [])
    def test_dynamic_target_lookup_matches_prepare_animation(self):
        first = self.builder()
        second = self.builder()
        current = self.mob.target
        self.scene.play(first, second)
        self.assertTrue(all(a.target_mobject is current for a in self.scene.calls[0][0]))
    def test_override_animate_product_is_not_reconstructed(self):
        product = self.native.Animation(self.mob)
        builder = self.builder()
        builder.overridden_animation = product
        self.scene.play(builder)
        self.assertIs(self.scene.calls[0][0][0], product)
    def test_override_options_keep_constructor_state_and_dispatch_rate_hook(self):
        calls, marker = [], object()
        base = self.native.Animation
        class Owned(base):
            def __init__(self, mob):
                calls.append("constructor")
                super().__init__(mob, run_time=7, lag_ratio=.5, remover=True)
                self.marker = marker
            def update_rate_info(self, **kwargs):
                calls.append(dict(kwargs))
                return super().update_rate_info(**kwargs)
        product = Owned(self.mob)
        builder = self.native._AnimationBuilder(self.mob)(
            run_time=0, lag_ratio=0, rate_func="linear", final_alpha_value=.25,
            remover=False, suspend_mobject_updating=True, name="chosen", time_span=(.1, .2))
        builder.overridden_animation = product
        self.assertIs(builder.build(), product)
        self.assertIs(product.marker, marker)
        self.assertEqual(calls[0], "constructor")
        self.assertEqual(len(calls), 2)
        self.assertEqual((product.run_time, product.lag_ratio), (0, 0))
        self.assertEqual((product.final_alpha_value, product.remover), (.25, False))
        self.assertTrue(product.suspend_mobject_updating)
        self.assertEqual((product.name, product.time_span), ("chosen", (.1, .2)))
        self.assertEqual(product.rate_func(.25), .25)
    def test_method_factory_receives_only_method_args_and_runs_once(self):
        calls = []
        product = self.native.Animation(self.mob, run_time=7)
        def travel(source, distance, *, direction):
            raise AssertionError("the ordinary mutation must not run")
        @self.native.override_animate(travel)
        def override(source, distance, *, direction):
            calls.append((source, distance, direction))
            return product
        self.native.Mobject.travel = travel
        builder = self.native._AnimationBuilder(self.mob)(run_time=2).travel(4, direction="right")
        self.assertEqual(calls, [(self.mob, 4, "right")])
        self.assertIs(builder.build(), product)
        self.assertIs(builder.build(), product)
        self.assertEqual(product.run_time, 2)
        self.assertEqual(calls, [(self.mob, 4, "right")])
    def test_override_without_options_never_calls_rate_hook_or_resets_defaults(self):
        class Owned(self.native.Animation):
            def update_rate_info(self, **kwargs):
                raise AssertionError("no timing was supplied")
        product = Owned(self.mob, run_time=7, remover=True, final_alpha_value=.4)
        builder = self.native._AnimationBuilder(self.mob)
        builder.overridden_animation = product
        before = vars(product).copy()
        self.assertIs(builder.build(), product)
        self.assertEqual(vars(product), before)
    def test_override_frame_duration_uses_shared_units_and_seconds_clear_binding(self):
        product = self.native.Animation(self.mob, run_time=7)
        product._fmn_derived_run_time = True
        builder = self.native._AnimationBuilder(self.mob)(run_time_frames=5)
        builder.overridden_animation = product
        self.assertIs(builder.build(), product)
        self.assertEqual(product.run_time_frames, 5)
        self.assertFalse(product._fmn_derived_run_time)
        product._fmn_frame_timing = object()
        product._fmn_timing_fps = 24
        builder = self.native._AnimationBuilder(self.mob)(run_time=.5)
        builder.overridden_animation = product
        builder.build()
        self.assertEqual(product.run_time, .5)
        self.assertIsNone(product.run_time_frames)
        self.assertNotIn("_fmn_frame_timing", vars(product))
        self.assertNotIn("_fmn_timing_fps", vars(product))
    def test_bad_override_options_fail_before_any_product_change(self):
        cases = [
            {"run_time": 1, "run_time_frames": 3}, {"run_time_frames": True},
            {"run_time_frames": 1.5}, {"run_time_frames": -1},
            {"run_time": float("nan")}, {"run_time": -1},
            {"run_time": 2, "time_span": (.5, .5)},
            {"run_time": 2, "rate_func": "unknown"},
            {"run_time": 2, "rate_func": object()},
            {"run_time": 2, "final_alpha_value": object()},
            {"run_time": 2, "unsupported": 1}, {"run_time": 2, "path_arc": 1},
        ]
        for options in cases:
            with self.subTest(options=options):
                product = self.native.Animation(self.mob, run_time=7, remover=True)
                before = vars(product).copy()
                builder = self.native._AnimationBuilder(self.mob)(**options)
                builder.overridden_animation = product
                with self.assertRaises((TypeError, ValueError, NotImplementedError)):
                    builder.build()
                self.assertEqual(vars(product), before)
    def test_override_rate_object_is_never_truth_tested_or_compared(self):
        class Rate:
            __hash__ = None
            def __bool__(self):
                raise AssertionError("rate truth value")
            def __eq__(self, other):
                raise AssertionError("rate equality")
            def __call__(self, alpha):
                return alpha * alpha
        rate = Rate()
        product = self.native.Animation(self.mob)
        builder = self.native._AnimationBuilder(self.mob)(rate_func=rate)
        builder.overridden_animation = product
        builder.build()
        self.assertIs(product.rate_func, rate)
    def test_override_rate_hook_failure_keeps_original_exception(self):
        error = RuntimeError("authored timing failure")
        class Owned(self.native.Animation):
            def update_rate_info(self, **kwargs):
                raise error
        product = Owned(self.mob, run_time=7)
        builder = self.native._AnimationBuilder(self.mob)(run_time=2)
        builder.overridden_animation = product
        with self.assertRaises(RuntimeError) as raised:
            self.scene.play(builder)
        self.assertIs(raised.exception, error)
        self.assertEqual(self.scene.calls, [])
    def test_active_group_override_is_rejected_without_changes(self):
        product = self.native.AnimationGroup(self.mob, run_time=7)
        product._composition_driver = object()
        before = vars(product).copy()
        builder = self.native._AnimationBuilder(self.mob)(run_time_frames=2, remover=True)
        builder.overridden_animation = product
        with self.assertRaisesRegex(RuntimeError, "active animation group"):
            builder.build()
        self.assertEqual(vars(product), before)
    def test_authored_group_intervals_are_not_replaced_by_builder_lag(self):
        class Authored(self.native.AnimationGroup):
            def build_animations_with_timings(self, lag):
                raise AssertionError("the authored interval table must be kept")
        child = self.native.Animation(self.mob)
        product = Authored(self.mob, run_time=7)
        product.anims_with_timings = [(child, .5, 2)]
        product._composition_initial_timings = ((id(child), 0, 1),)
        builder = self.native._AnimationBuilder(self.mob)(lag_ratio=.5)
        builder.overridden_animation = product
        self.assertIs(builder.build(), product)
        self.assertEqual(product.anims_with_timings, [(child, .5, 2)])
        self.assertEqual(product.run_time, 7)
    def test_arguments_can_still_only_be_set_once(self):
        builder = self.builder(run_time=2)
        with self.assertRaises(ValueError):
            builder.set_anim_args(run_time=3)
    def test_empty_play_preserves_original_return(self):
        result = self.scene.play()
        self.assertEqual(result[0], ())
        self.assertIs(result, self.scene.calls[0])
    def test_nonbuilder_unknown_input_is_left_for_existing_validation(self):
        marker = object()
        self.scene.play(marker)
        self.assertIs(self.scene.calls[0][0][0], marker)
    def test_reinstallation_preserves_later_authored_methods(self):
        replacement = lambda *args, **kwargs: "authored"
        self.native.Scene.play = replacement
        self.g["_requires_python_animation"] = replacement
        playback.install_scene_playback(self.native)
        self.assertIs(self.native.Scene.play, replacement)
        self.assertIs(self.g["_requires_python_animation"], replacement)
    def test_scene_subclass_super_dispatch_does_not_duplicate_build(self):
        parent, seen = self.native.Scene, []
        class Scene(parent):
            def play(self, *args, **kwargs):
                seen.append(args)
                return super().play(*args, **kwargs)
        scene = Scene()
        builder = self.builder()
        scene.play(builder)
        self.assertEqual(len(scene.calls), 1)
        self.assertEqual(seen, [(builder,)])
    def test_wrapped_method_preserves_public_identity(self):
        self.assertEqual(self.native.Scene.play.__name__, self.original.__name__)
        self.assertEqual(self.native.Scene.play.__qualname__, self.original.__qualname__)
        self.assertIs(self.native.Scene.play.__wrapped__, self.original)
    def test_uninstalled_route_receives_builder_as_negative_control(self):
        builder = self.builder(time_span=(0., 1.))
        self.original(self.scene, builder)
        self.assertIs(self.scene.calls[0][0][0], builder)
        self.assertEqual(self.scene.routes, [[]])

    def test_actual_wheel_initializer_installs_playback_without_public_leaks(self):
        native = environment()
        native.__name__ = "manimlib.manimlib"
        original_scene = native.Scene
        source = (ROOT / "python/manimlib/__init__.py").read_text()
        tree = ast.parse(source)
        aliases = next(ast.literal_eval(node.value) for node in tree.body
                       if isinstance(node, ast.Assign) and any(
                           isinstance(target, ast.Name) and target.id == "_REFERENCE_CLASS_BY_RUST_HELPER"
                           for target in node.targets))
        package = types.ModuleType("manimlib")
        package.__path__ = []
        distribution = types.ModuleType("fmn_python")
        distribution.__path__ = []
        distribution._ensure_exclusive_manimlib_namespace = lambda: None
        shapes = types.ModuleType("manimlib.protocol_shapes")
        for name in aliases.values():
            value = type(name, (), {})
            setattr(native, name, value)
            setattr(shapes, name, value)
        for name in ("__version__", "__distribution__", "__franken_manim__", "__abi_policy__",
                     "__engine__", "__thread_policy__", "__reference_commit__"):
            setattr(native, name, "native-boundary-fixture")
        authority = types.ModuleType("fmn_python.library_constructor_authority")
        authority.REFERENCE_CLASS_BY_RUST_HELPER = aliases
        authority.REFERENCE_MODULE_BY_RUST_HELPER = {key: shapes.__name__ for key in aliases}
        provenance = types.ModuleType("fmn_python.schema_provenance")
        provenance.SchemaProvenanceError = ValueError
        provenance.apply_schema_placeholder_provenance = lambda module: None
        rendering = types.ModuleType("fmn_python.rendering")
        rendering.install_scene_rendering = lambda module: None
        modules = {module.__name__: module for module in
                   (native, package, distribution, shapes, authority, provenance, rendering)}
        fading = types.ModuleType("fmn_python.fading")
        fading.install_fading = lambda module: None
        modules["fmn_python.fading"] = fading
        initialization = types.ModuleType("fmn_python.initialization")
        initialization.initialize = lambda module: playback.install_scene_playback(module)
        modules["fmn_python.initialization"] = initialization
        modules["fmn_python.playback"] = playback
        with patch.dict(sys.modules, modules):
            exec(compile(source, "manimlib/__init__.py", "exec"), vars(package))
            self.assertIs(package.Scene, original_scene)
            mob, scene = native.Mobject(), package.Scene()
            result = scene.play(native._AnimationBuilder(mob)(final_alpha_value=.5).shift(4))
            self.assertIsInstance(result[0][0], native._MethodAnimation)
            self.assertEqual(scene.routes, [[True]])
            self.assertEqual({name for name in vars(package) if not name.startswith("_")},
                             {name for name in vars(native) if not name.startswith("_")})


if __name__ == "__main__":
    unittest.main()
