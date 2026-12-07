"""Production Scene lowering and family-alpha methods with modeled native execution.

The local geometry, lifecycle setup, and clock below are explicit test doubles.
Installed-extension acceptance is separate; no pixel/native proof is implied.
"""
import ast
import importlib.util
import math
from pathlib import Path
from types import ModuleType
import unittest

import numpy as np

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("live_rates_under_test", ROOT / "python/fmn_python/live_rates.py")
live_rates = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(live_rates)


def environment(install=True):
    native = ModuleType("manimlib.live_rates_fixture")
    g = vars(native)
    def linear(t):
        return t
    def smooth(t):
        return t*t*(3-2*t)
    class Mobject:
        def __init__(self):
            self.bound = False
        def _is_bound(self):
            return self.bound
        # live_rates routes an updater-carrying family through callbacks (fm-k00v).
        def get_family(self):
            return [self]
        def get_updaters(self):
            return []
    class CameraFrame(Mobject):
        pass
    class PureRateFunction:
        def __init__(self, function):
            self.function = function
        def __call__(self, alpha):
            return self.function(alpha)
    class Animation:
        _native_kind = None
        def __init__(self, rate_func=None, run_time=1., time_span=None, lag_ratio=0., family_size=1):
            self.rate_func, self.run_time, self.time_span, self.lag_ratio = rate_func, run_time, time_span, lag_ratio
            self.mobject = Mobject()
            self.remover, self.suspend_mobject_updating, self.final_alpha_value = False, False, 1.
            self.family_size, self.values = family_size, []
        def _ensure_runtime_defaults(self):
            if self.rate_func is None:
                self.rate_func = linear
        def begin(self):
            self._ensure_runtime_defaults()
            self.families = [(index,) for index in range(self.family_size)]
            self.interpolate(0)
        def interpolate(self, alpha):
            self.current_alpha = alpha
            self.interpolate_mobject(alpha)
        def interpolate_submobject(self, index, alpha):
            self.values.append((self.current_alpha, index, float(alpha)))
        def update_mobjects(self, dt):
            pass
        def finish(self):
            self.interpolate(self.final_alpha_value)
        def clean_up_from_scene(self, scene):
            pass
    class Transform(Animation):
        _native_kind, _target_attr = "transform", "target_mobject"
        def __init__(self, *args, **kwargs):
            super().__init__(*args, **kwargs)
            self.target_mobject = Mobject()
        def _native_target(self):
            return self.target_mobject
        def _native_params(self):
            return {}
    class Unsupported(Transform):
        _native_kind, _target_attr = "cyclic_replace", None
    class AnimationGroup(Animation):
        _native_kind, _default_lag_ratio = "animation_group", 0.
        def __init__(self, *children, **kwargs):
            super().__init__(**kwargs)
            self.animations = list(children)
            self.abort_count = 0
        def abort(self):
            self.abort_count += 1
        def _native_params(self):
            return {}
    class Builder:
        def __init__(self, animation):
            self.overridden_animation, self.calls = animation, 0
        def build(self):
            self.calls += 1
            return self.overridden_animation
    class Scene:
        def __init__(self, fps=60):
            self.fps, self.playing, self.executions = fps, False, []
            self.lower_only = False
            # This double binds mobjects without rooting them; the rooting
            # record is covered by the composition and movement doubles.
            self.mobjects = []
            self.family_projections = []
        def add(self, mob):
            mob.bound = True
            mob._scene = self
        _adopt = add
        def _project_families(self, roots, factory, adopt):
            # Only record the native projection boundary, never fake geometry.
            self.family_projections.append((roots, factory, adopt))
        def _play_animations(self, specs, callbacks, camera, duration, rate, lag):
            run_time = duration[0] if duration is not None else None
            self.executions.append((specs, callbacks, camera, run_time, rate, lag))
            if self.lower_only:
                return self.executions[-1]
            self.playing = True
            try:
                for callback in callbacks:
                    if callback is not None:
                        callback.begin()
                duration = run_time or max((spec[3] or 1 for spec in specs), default=1)
                for frame in range(1, math.ceil(duration*self.fps)+1):
                    for callback in callbacks:
                        if callback is not None:
                            callback.update_mobjects(1/self.fps)
                            callback.interpolate(min(frame / self.fps / duration, 1))
                for callback in callbacks:
                    if callback is not None:
                        callback.finish()
            finally:
                self.playing = False
            return self.executions[-1]
    class _CompositionCallbackDriver:
        pass
    def ensure_root(group):
        group.root_prepared = True
        if group.mobject is None:
            group.mobject = Mobject()
        return group.mobject
    def requires(animation):
        return not getattr(animation, "_native_kind", None) or bool(getattr(animation, "authored", False))
    g.update(Animation=Animation, Transform=Transform, Unsupported=Unsupported,
             AnimationGroup=AnimationGroup, Scene=Scene, Mobject=Mobject,
             _BridgeMobject=Mobject, CameraFrame=CameraFrame, _AnimationBuilder=Builder,
             _PureRateFunction=PureRateFunction,
             _CompositionCallbackDriver=_CompositionCallbackDriver,
             _fmn_ensure_composition_root=ensure_root,
             _requires_python_animation=requires, _python_composition_members=lambda group: [],
             _RATE_FUNC_NAMES={linear:"linear", smooth:"smooth"}, linear=linear, smooth=smooth,
             prepare_animation=lambda builder:builder.build(), np=np, _vec3=tuple)
    bootstrap = ROOT / "python/manimlib_bootstrap.py"
    tree = ast.parse(bootstrap.read_text())
    helpers = [node for node in tree.body if isinstance(node, ast.FunctionDef)
               and node.name in {"_native_scene_shell_factory", "_adopt_padding_ghosts"}]
    scene_node = next(node for node in tree.body if isinstance(node, ast.ClassDef) and node.name == "Scene")
    method_names = ("play", "_record_played_roots", "_project_unrooted")
    methods = [node for node in scene_node.body if isinstance(node, ast.FunctionDef)
               and node.name in method_names]
    if {node.name for node in methods} != set(method_names):
        raise RuntimeError("Production Scene playback definitions are missing")
    # ubs:ignore -- executes only definitions AST-parsed from this repository's fixed bootstrap file.
    exec(compile(ast.Module(helpers + methods, []), str(bootstrap), "exec"), g)
    for name in method_names:
        setattr(Scene, name, g[name])
    source = ROOT / "python/manimlib/_animation_semantics.py"
    installer = next(node for node in ast.parse(source.read_text()).body if isinstance(node, ast.FunctionDef) and node.name == "install")
    names = {"get_sub_alpha", "time_spanned_alpha", "interpolate_mobject"}
    nodes = [node for node in installer.body if isinstance(node, ast.FunctionDef) and node.name in names]
    assert {node.name for node in nodes} == names
    # ubs:ignore -- executes only definitions AST-parsed from this repository's animation semantics file.
    exec(compile(ast.Module(nodes, []), str(source), "exec"), g)
    for name in names:
        setattr(Animation, name, g[name])
    if install:
        live_rates.install_live_rates(native)
    return native


class LiveRateTests(unittest.TestCase):
    def setUp(self):
        self.n = environment()
        self.scene = self.n.Scene()

    def test_negative_control_samples_callable_before_native_play(self):
        n = environment(False)
        scene, phases = n.Scene(), []
        scene.play(n.Transform(rate_func=lambda t: phases.append(scene.playing) or t))
        self.assertEqual(phases, [False] * 31)
        self.assertEqual(scene.executions[0][0][0][0], "transform")

    def test_leaf_custom_rate_runs_only_at_lifecycle_samples(self):
        phases = []
        animation = self.n.Transform(rate_func=lambda t:phases.append(self.scene.playing) or t*t)
        self.scene.play(animation)
        self.assertEqual(len(phases), 62)
        self.assertTrue(all(phases))
        self.assertEqual(self.scene.executions[0][0][0][0], "python_callback")
        self.assertAlmostEqual(animation.values[1][2], (1/60)**2)

    def test_sixty_hz_curve_keeps_detail_between_old_thirty_hz_samples(self):
        curve = lambda t:t + .02*math.sin(30*math.pi*t)
        animation = self.n.Transform(rate_func=curve)
        self.scene.play(animation)
        self.assertAlmostEqual(animation.values[1][2], 1/60+.02)
        old_interpolant = (curve(0)+curve(1/30))/2
        self.assertGreater(abs(animation.values[1][2] - old_interpolant), .019)

    def test_global_custom_curve_does_not_create_a_native_table(self):
        phases = []
        rate = lambda t:phases.append(self.scene.playing) or t**3
        animation = self.n.Transform()
        self.scene.play(animation, rate_func=rate)
        self.assertTrue(all(phases))
        self.assertIsNone(self.scene.executions[0][4])
        self.assertIs(animation.rate_func, rate)

    def test_global_override_applies_to_all_supported_top_level_members(self):
        first, second = self.n.Transform(rate_func=lambda t:0), self.n.Animation(rate_func=lambda t:0)
        self.scene.play(first, second, rate_func=lambda t:t*t)
        self.assertAlmostEqual(first.values[1][2], (1/60)**2)
        self.assertEqual(first.values, second.values)
        self.assertIsNone(self.scene.executions[0][4])

    def test_group_curve_is_not_written_onto_children(self):
        child_rate, group_rate = lambda t:t*t, lambda t:t**3
        child = self.n.Transform(rate_func=child_rate)
        group = self.n.AnimationGroup(child)
        self.scene.lower_only = True
        self.scene.play(group, rate_func=group_rate)
        self.assertIs(group.rate_func, group_rate)
        self.assertIs(child.rate_func, child_rate)
        self.assertEqual(self.scene.executions[0][0][0][0], "python_callback")

    def test_own_group_curve_selects_callback_without_evaluation(self):
        def rate(t):
            raise AssertionError("route inspection evaluated the curve")
        group = self.n.AnimationGroup(self.n.Transform(), rate_func=rate)
        self.assertTrue(self.n._requires_python_animation(group))

    def test_catalog_curves_remain_native(self):
        for rate in (None, self.n.linear, self.n.smooth, "linear"):
            self.scene.play(self.n.Transform(rate_func=rate))
            self.assertEqual(self.scene.executions[-1][0][0][0], "transform")

    def test_catalog_string_global_override_works_on_callback(self):
        animation = self.n.Transform(rate_func=lambda t:t*t)
        animation.authored = True
        self.scene.play(animation, rate_func="linear")
        self.assertAlmostEqual(animation.values[1][2], 1/60)
        self.assertEqual(self.scene.executions[0][4], "linear")

    def test_own_catalog_string_is_resolved_for_authored_callback(self):
        animation = self.n.Transform(rate_func="smooth")
        animation.authored = True
        self.scene.play(animation)
        self.assertAlmostEqual(animation.values[1][2], self.n.smooth(1/60))

    def test_invalid_catalog_raises_before_execution(self):
        with self.assertRaisesRegex(ValueError, "unknown rate function"):
            self.scene.play(self.n.Transform(), rate_func="missing")
        self.assertEqual(self.scene.executions, [])

    def test_unhashable_callable_runs_without_hash_or_equality_probes(self):
        class Curve:
            __hash__ = None
            def __eq__(self, other):
                raise AssertionError("equality probe")
            def __call__(self, t):
                return t*t
        animation = self.n.Transform(rate_func=Curve())
        self.scene.play(animation)
        self.assertAlmostEqual(animation.values[1][2], (1/60)**2)

    def test_builder_is_prepared_once_for_global_curve(self):
        builder = self.n._AnimationBuilder(self.n.Transform())
        self.scene.play(builder, rate_func=lambda t:t)
        self.assertEqual(builder.calls, 1)

    def test_bad_builder_product_never_enters_play(self):
        builder = self.n._AnimationBuilder(object())
        with self.assertRaisesRegex(TypeError, "must return an Animation"):
            self.scene.play(builder, rate_func=lambda t:t)
        self.assertEqual(self.scene.executions, [])

    def test_lag_and_time_span_evaluate_at_true_sub_alpha(self):
        animation = self.n.Transform(rate_func=lambda t:t*t, time_span=(.2, .8), lag_ratio=.4, family_size=2)
        self.scene.play(animation)
        frame = [value for value in animation.values if np.isclose(value[0], .5)]
        expected = [(.5*1.4)**2, (.5*1.4-.4)**2]
        np.testing.assert_allclose([row[2] for row in frame], expected, atol=1e-14)

    def test_final_alpha_still_runs_through_curve(self):
        animation = self.n.Transform(rate_func=lambda t:t*t)
        animation.final_alpha_value = .25
        self.scene.play(animation)
        self.assertEqual(animation.values[-1], (.25, 0, .0625))

    def test_live_rate_replacement_is_not_constructor_cached(self):
        animation = self.n.Transform(rate_func=self.n.linear)
        self.assertFalse(self.n._requires_python_animation(animation))
        animation.rate_func = lambda t:t*t
        self.assertTrue(self.n._requires_python_animation(animation))
        animation.rate_func = self.n.linear
        self.assertFalse(self.n._requires_python_animation(animation))

    def test_rate_error_retains_exception_identity(self):
        error = ValueError("rate failed")
        def rate(t):
            if t > 0:
                raise error
            return t
        with self.assertRaises(ValueError) as raised:
            self.scene.play(self.n.Transform(rate_func=rate))
        self.assertIs(raised.exception, error)

    def test_play_runtime_and_lag_overrides_are_not_lost(self):
        animation = self.n.Transform(rate_func=lambda t:t*t, family_size=2)
        self.scene.play(animation, run_time=.5, lag_ratio=.75)
        self.assertEqual(animation.run_time, .5)
        self.assertEqual(animation.lag_ratio, .75)
        self.assertEqual(self.scene.executions[0][3], .5)
        self.assertEqual(self.scene.executions[0][5], .75)

    def test_mixed_play_evaluates_supported_members_at_their_actual_sub_alpha(self):
        class Curve:
            __hash__ = None

            def __eq__(self, other):
                raise AssertionError("rate equality is not a catalog lookup")

            def __call__(self, alpha):
                return alpha ** 3

        def inactive(alpha):
            self.fail("the play override replaced this rate")

        rate = Curve()
        supported = self.n.Transform(family_size=2, lag_ratio=.5)
        native = self.n.Unsupported(rate_func=inactive)
        self.scene.play(supported, native, rate_func=rate)
        specs, callbacks, _, _, table, _ = self.scene.executions[0]
        self.assertEqual([spec[0] for spec in specs], ["python_callback", "cyclic_replace"])
        self.assertEqual(callbacks, [supported, None])
        self.assertIsNone(specs[1][4])
        self.assertEqual(table, [(k / 30) ** 3 for k in range(31)])
        first_sample = next(value for frame, member, value in supported.values
                            if frame == 1 / 60 and member == 0)
        self.assertEqual(first_sample, ((1 / 60) * 1.5) ** 3)

    def test_native_sibling_rate_failure_restores_prior_callback_rate(self):
        def prior(alpha):
            return alpha

        failure = ValueError("native rate sample failed")
        def fail(alpha):
            raise failure

        supported = self.n.Transform(rate_func=prior)
        with self.assertRaises(ValueError) as raised:
            self.scene.play(self.n.Unsupported(), supported, rate_func=fail)
        self.assertIs(raised.exception, failure)
        self.assertIs(supported.rate_func, prior)
        self.assertEqual(self.scene.executions, [])

    def test_unknown_native_leaf_is_not_reinterpreted(self):
        animation = self.n.Unsupported(rate_func=lambda t:t)
        self.assertFalse(self.n._requires_python_animation(animation))

    def test_reinstallation_preserves_later_replacements(self):
        scene_type = self.n.Scene
        replacement = lambda *args:None
        self.n.Scene.play = replacement
        live_rates.install_live_rates(self.n)
        self.assertIs(self.n.Scene, scene_type)
        self.assertIs(self.n.Scene.play, replacement)

    def test_new_callback_group_gets_root_and_scene_context(self):
        group = self.n.AnimationGroup(self.n.Transform(), rate_func=lambda t:t)
        group.mobject = None
        original = self.scene._play_animations
        contexts = []
        def execute(*args):
            contexts.append(group._composition_scene)
            return original(*args)
        self.scene._play_animations = execute
        self.scene.lower_only = True
        self.scene.play(group)
        self.assertTrue(group.root_prepared)
        self.assertEqual(contexts, [self.scene])
        self.assertFalse(hasattr(group, "_composition_scene"))

    def test_nested_custom_group_is_prepared_and_prior_context_restored(self):
        child = self.n.AnimationGroup(rate_func=lambda t:t)
        child.mobject = None
        parent = self.n.AnimationGroup(child, rate_func=lambda t:t*t)
        marker = object()
        child._composition_scene = marker
        self.scene.lower_only = True
        self.scene.play(parent)
        self.assertTrue(child.root_prepared)
        self.assertTrue(parent.root_prepared)
        self.assertIs(child._composition_scene, marker)

    def test_builder_returned_group_is_prepared(self):
        group = self.n.AnimationGroup(rate_func=lambda t:t)
        group.mobject = None
        builder = self.n._AnimationBuilder(group)
        self.scene.lower_only = True
        self.scene.play(builder)
        self.assertEqual(builder.calls, 1)
        self.assertTrue(group.root_prepared)

    def test_group_failure_unwinds_and_restores_context(self):
        group = self.n.AnimationGroup(rate_func=lambda t:t)
        error = RuntimeError("native play failed")
        def fail(*args):
            raise error
        self.scene._play_animations = fail
        with self.assertRaises(RuntimeError) as raised:
            self.scene.play(group)
        self.assertIs(raised.exception, error)
        self.assertEqual(group.abort_count, 1)
        self.assertFalse(hasattr(group, "_composition_scene"))

    def test_group_cycle_fails_before_play(self):
        group = self.n.AnimationGroup(rate_func=lambda t:t)
        group.animations.append(group)
        with self.assertRaisesRegex(ValueError, "contains a cycle"):
            self.scene.play(group)
        self.assertEqual(self.scene.executions, [])

    def test_duplicate_group_identity_is_prepared_once(self):
        group = self.n.AnimationGroup(rate_func=lambda t:t)
        calls = []
        previous = self.n._fmn_ensure_composition_root
        def prepare(item):
            calls.append(item)
            return previous(item)
        self.n._fmn_ensure_composition_root = prepare
        self.scene.lower_only = True
        self.scene.play(group, group)
        self.assertEqual(calls, [group])

    def test_declared_rate_reaches_native_admission_without_probing(self):
        calls = []
        declaration = self.n._PureRateFunction(lambda alpha: calls.append(alpha) or alpha)
        animation = self.n.Transform(rate_func=declaration)
        self.scene.lower_only = True
        self.scene.play(animation)
        specs, callbacks, _, _, _, _ = self.scene.executions[-1]
        self.assertIs(specs[0][4], declaration)
        self.assertEqual(callbacks, [None])
        self.assertEqual(calls, [])

    def test_live_rate_observes_public_phase_changes_without_early_sampling(self):
        from fmn_python.scene_phases import install_scene_phases

        Scene, events = self.n.Scene, []
        def direct_helper(self, animations):
            raise AssertionError("active phase must delegate to the native controller")
        for name in ("begin_animations", "progress_through_animations", "finish_animations"):
            setattr(Scene, name, direct_helper)
        context = install_scene_phases(vars(self.n))

        class Phases(Scene):
            def begin_animations(self, animations):
                self.factor, self.phase = .5, "begin"
                super().begin_animations(animations)

            def progress_through_animations(self, animations):
                self.factor, self.phase = .25, "progress"
                super().progress_through_animations(animations)

            def finish_animations(self, animations):
                self.factor, self.phase = .75, "finish"
                super().finish_animations(animations)

            def _play_animations(self, specs, callbacks, camera, duration, rate, lag):
                self.executions.append((specs, callbacks, camera, duration, rate, lag))
                # Only the native clock/controller is modeled. Actual shipped
                # lowering, family-alpha evaluation and Scene dispatch run.
                class Controller:
                    def begin(self):
                        for callback in callbacks:
                            callback.begin()
                    def progress(self):
                        for alpha in (.25, .5, .75, 1.0):
                            for callback in callbacks:
                                callback.interpolate(alpha)
                    def finish(self):
                        for callback in callbacks:
                            callback.finish()
                vars(self)["_fmn_scene_phase_dispatch"](Controller())

        scene = Phases(fps=4)
        scene.factor, scene.phase = 99, "before-play"
        def live(alpha):
            events.append((scene.phase, float(alpha), scene.factor))
            return scene.factor * alpha
        declaration = self.n._PureRateFunction(live)
        animation = self.n.Transform(rate_func=declaration.function)
        with context(scene, (animation,)):
            scene.play(animation)
        specs, callbacks, _, _, payload, _ = scene.executions[-1]
        self.assertEqual(specs[0][0], "python_callback")
        self.assertEqual(callbacks, [animation])
        self.assertIsNone(payload)
        self.assertIsNone(specs[0][4])
        self.assertIs(animation.rate_func, live)
        self.assertEqual(events, [("begin", 0.0, .5),
                                 ("progress", .25, .25), ("progress", .5, .25),
                                 ("progress", .75, .25), ("progress", 1.0, .25),
                                 ("finish", 1.0, .75)])
        self.assertEqual([value for _, _, value in animation.values],
                         [0, .0625, .125, .1875, .25, .75])
        self.assertNotIn("_fmn_scene_phase_dispatch", vars(scene))

    def test_replacing_live_easing_with_pure_or_catalog_rate_admits_native_root(self):
        def inactive(alpha):
            self.fail("the prior live easing was evaluated")

        pure = self.n._PureRateFunction(lambda alpha: alpha ** 3)
        self.scene.lower_only = True
        for active, payload in ((pure, pure), (self.n.linear, "linear")):
            for root in (self.n.Transform(rate_func=inactive),
                         self.n.AnimationGroup(self.n.Transform(), rate_func=inactive)):
                with self.subTest(rate=active, root=type(root).__name__):
                    self.scene.play(root, rate_func=active)
                    specs, callbacks, _, _, global_payload, _ = self.scene.executions[-1]
                    self.assertEqual(callbacks, [None])
                    self.assertEqual(specs[0][4], None if active is pure else "linear")
                    self.assertEqual(global_payload, payload)
                    self.assertIs(root.rate_func, active)

    def test_pure_override_keeps_independent_authored_callback_visible_to_admission(self):
        pure = self.n._PureRateFunction(lambda alpha: self.fail("unexpected probe"))
        root = self.n.Transform(rate_func=lambda alpha: alpha)
        root.authored = True
        self.scene.lower_only = True
        self.scene.play(root, rate_func=pure)
        specs, callbacks, _, _, global_payload, _ = self.scene.executions[-1]
        self.assertEqual(callbacks, [root])
        self.assertIs(global_payload, pure)
        self.assertIs(specs[0][4], pure)

    def test_callback_selection_retains_declaration_for_native_refusal(self):
        for reason in ("authored", "updater"):
            with self.subTest(reason=reason):
                native = environment()
                scene = native.Scene()
                scene.lower_only = True
                calls = []
                declaration = native._PureRateFunction(lambda alpha: calls.append(alpha) or alpha)
                animation = native.Transform(rate_func=declaration)
                if reason == "authored":
                    animation.authored = True
                else:
                    animation.mobject.get_updaters = lambda: [object()]
                scene.play(animation)
                specs, callbacks, _, _, _, _ = scene.executions[-1]
                self.assertEqual(specs[0][0], "python_callback")
                self.assertIs(callbacks[0], animation)
                self.assertIs(specs[0][4], declaration)
                self.assertEqual(calls, [])

    def test_ordinary_override_does_not_retain_an_inactive_declaration(self):
        declaration = self.n._PureRateFunction(lambda _: self.fail("inactive rate was called"))
        animation = self.n.Transform(rate_func=declaration)
        animation.authored = True
        self.scene.lower_only = True
        self.scene.play(animation, rate_func=self.n.linear)
        specs, callbacks, _, _, _, _ = self.scene.executions[-1]
        self.assertIs(callbacks[0], animation)
        self.assertIsNone(specs[0][4])
        self.assertIs(animation.rate_func, self.n.linear)

    def test_camera_declaration_is_not_lost_when_no_drawable_spec_is_emitted(self):
        calls = []
        rooted = []
        self.scene.add = rooted.append
        declaration = self.n._PureRateFunction(lambda alpha: calls.append(alpha) or alpha)
        animation = self.n.Transform(rate_func=declaration)
        animation.mobject = self.n.CameraFrame()
        animation.target_mobject = self.n.CameraFrame()
        animation.mobject._core = object()
        animation.target_mobject._core = object()
        self.scene.lower_only = True
        self.scene.play(animation)
        specs, callbacks, camera, _, rate, _ = self.scene.executions[-1]
        self.assertEqual(specs, [])
        self.assertEqual(callbacks, [])
        self.assertEqual(camera, (animation.mobject._core, animation.target_mobject._core))
        self.assertIs(rate, declaration)
        self.assertEqual(calls, [])
        self.assertEqual(rooted, [])

    def test_camera_with_declared_drawable_keeps_removed_frame_unrooted(self):
        declaration = self.n._PureRateFunction(lambda _: self.fail("rate was probed"))
        camera = self.n.Transform(rate_func=self.n.linear)
        camera.mobject = self.n.CameraFrame()
        camera.target_mobject = self.n.CameraFrame()
        camera.mobject._core = object()
        camera.target_mobject._core = object()
        drawable = self.n.Transform(rate_func=declaration)
        rooted = []
        self.scene.add = rooted.append
        self.scene.lower_only = True
        self.scene.play(camera, drawable)
        self.assertEqual(rooted, [])
        self.assertIs(self.scene.executions[-1][0][0][4], declaration)

    def test_ordinary_override_clears_inactive_native_root_and_camera_declarations(self):
        declaration = self.n._PureRateFunction(lambda _: self.fail("inactive rate was called"))
        animation = self.n.Transform(rate_func=declaration)
        self.scene.lower_only = True
        self.scene.play(animation, rate_func=self.n.linear)
        self.assertIsNone(self.scene.executions[-1][0][0][4])
        self.assertEqual(self.scene.executions[-1][4], "linear")

        camera = self.n.Transform(rate_func=declaration)
        camera.mobject = self.n.CameraFrame()
        camera.target_mobject = self.n.CameraFrame()
        camera.mobject._core = object()
        camera.target_mobject._core = object()
        rooted = []
        self.scene.add = rooted.append
        self.scene.play(camera, rate_func=self.n.linear)
        self.assertEqual(rooted, [camera.mobject])
        self.assertEqual(self.scene.executions[-1][4], "linear")

    def test_override_preserves_active_nested_declarations(self):
        declaration = self.n._PureRateFunction(lambda _: self.fail("rate was probed"))
        group = self.n.AnimationGroup(self.n.Transform(rate_func=declaration),
                                      rate_func=declaration)
        self.scene.lower_only = True
        self.scene.play(group, rate_func=self.n.linear)
        spec = self.scene.executions[-1][0][0]
        self.assertIsNone(spec[4])
        self.assertIs(spec[6]["members"][0][4], declaration)

    def test_native_extra_operands_bind_without_rooting_during_planning(self):
        rooted, adopted = [], []
        def add(mobject):
            rooted.append(mobject)
            mobject.bound = True
        def adopt(mobject):
            adopted.append(mobject)
            mobject.bound = True
        self.scene.add, self.scene._adopt = add, adopt
        animation = self.n.Transform()
        extra = self.n.Mobject()
        animation._native_extra_mobjects = (extra,)
        self.scene.lower_only = True
        self.scene.play(animation)
        self.assertEqual(rooted, [])
        self.assertEqual(adopted, [animation.mobject, animation.target_mobject, extra])
        self.assertTrue(extra._is_bound())


if __name__ == "__main__":
    unittest.main()
