"""Python protocol tests; fixture records are not native-render acceptance."""

import ast
import copy
import importlib.util
from pathlib import Path
from types import ModuleType
import unittest

import numpy as np


SOURCE = Path(__file__).resolve().parents[1] / "crates/fmn-python/python/manimlib/_animation_semantics.py"
spec = importlib.util.spec_from_file_location("animation_protocol_under_test", SOURCE)
protocol = importlib.util.module_from_spec(spec)
spec.loader.exec_module(protocol)


def fixture():
    native = ModuleType("fixture_native")

    class Mobject:
        pointlike_data_keys = ("point",)

        def __init__(self, point=(0, 0, 0)):
            self.submobjects = []
            self.anchor = (0.0, 0.0, 0.0)
            self.data = np.zeros(1, dtype=[("point", float, (3,)), ("rgba", float, (4,))])
            self.data["point"] = point
            self.uniforms = {"opacity": 1.0}
            self.locked_data_keys = set()
            self.const_data_keys = set()
            self.locked_uniform_keys = set()
            self.suspended = False
            self.lock_calls = 0
            self.changed = 0

        def copy(self):
            return copy.deepcopy(self)

        def get_family(self):
            return [self]

        def has_points(self):
            return len(self.data) > 0

        def _style_data(self):
            if len(self.data):
                return self.data
            if not hasattr(self, "_data_defaults"):
                self._data_defaults = np.ones(1, dtype=self.data.dtype)
            return self._data_defaults

        def get_bounding_box(self):
            if len(self.data):
                pts = self.data["point"]
                low, high = pts.min(axis=0), pts.max(axis=0)
                return np.array([low, 0.5 * (low + high), high], dtype=float)
            return np.array([self.anchor] * 3, dtype=float)

        def get_center(self):
            return self.get_bounding_box()[1]

        def _set_point_free_anchor(self, point):
            self.anchor = tuple(float(v) for v in point)
            return True

        def is_aligned_with(self, other):
            return self.data.shape == other.data.shape

        def align_data_and_family(self, other):
            assert self.is_aligned_with(other)

        def note_changed_data(self):
            self.changed += 1

        def set_animating_status(self, status):
            self.animating = status

        def _is_updating_suspended(self):
            return self.suspended

        def suspend_updating(self):
            self.suspended = True

        def resume_updating(self):
            self.suspended = False

        def has_updaters(self):
            return False

        def get_center(self):
            points = self.data["point"]
            return points.mean(axis=0) if len(points) else np.zeros(3)

        def _set_point_free_anchor(self, center):
            # The fixture's sole mobject is point-bearing by default. The
            # point-free case retains an explicit anchor, like the real portal.
            self.point_free_anchor = tuple(center)

        def lock_matching_data(self, start, target):
            self.lock_calls += 1
            self.locked_data_keys.update(
                key for key in self.data.dtype.names
                if np.array_equal(start.data[key], target.data[key])
            )

        def unlock_data(self):
            self.locked_data_keys.clear()

        def update(self, dt):
            pass

    class CameraFrame(Mobject):
        pass

    class Animation:
        pass

    class NativeAnimation(Animation):
        pass

    def refuse(name, options):
        for key, blocked in options:
            if blocked:
                raise NotImplementedError(f"{name}: {key}")

    class Transform(NativeAnimation):
        _native_kind = "transform"
        _target_attr = "target_mobject"

        def __init__(self, mobject, target_mobject=None, path_arc=0.0,
                     path_arc_axis=(0, 0, 1), path_func=None, **kwargs):
            # The bootstrap constructor's pre-callback contract.
            if path_func is not None:
                routed_arc = getattr(path_func, "_fmn_path_arc", None)
                if routed_arc is None:
                    refuse("Transform()", [("path_func", True)])
                path_arc = float(routed_arc)
                path_arc_axis = getattr(path_func, "_fmn_path_axis", path_arc_axis)
            super().__init__(mobject, **kwargs)
            self.target_mobject = target_mobject
            self.path_arc = float(path_arc)
            self.path_arc_axis = tuple(path_arc_axis)
            self.path_func = path_func

    class GrowFromPoint(Transform):
        def create_starting_mobject(self):
            start = self.mobject.copy()
            start.data["point"] = 0
            return start

    class ReplacementTransform(Transform):
        pass

    class TransformFromCopy(Transform):
        pass

    class DrawBorderThenFill(NativeAnimation):
        pass

    class FadeTransform(Transform):
        pass

    class FadeTransformPieces(FadeTransform):
        pass

    class AnimationGroup(NativeAnimation):
        pass

    def straight(start, end, alpha):
        return (1 - alpha) * start + alpha * end

    straight._fmn_path_arc = 0.0

    def requires(animation):
        if not getattr(animation, "_native_kind", None):
            return True
        if not isinstance(animation, Transform) or animation._target_attr is None:
            return False
        for name in ("begin", "finish", "update_mobjects", "interpolate",
                     "interpolate_mobject", "interpolate_submobject", "clean_up_from_scene"):
            method = getattr(animation, name)
            if getattr(method, "__func__", method) is not getattr(Transform, name):
                return True
        return False

    native.__dict__.update(
        Mobject=Mobject, CameraFrame=CameraFrame,
        Animation=Animation, _NativeAnimation=NativeAnimation,
        Transform=Transform, GrowFromPoint=GrowFromPoint,
        ReplacementTransform=ReplacementTransform,
        TransformFromCopy=TransformFromCopy, DrawBorderThenFill=DrawBorderThenFill,
        FadeTransform=FadeTransform, FadeTransformPieces=FadeTransformPieces,
        AnimationGroup=AnimationGroup, _np=np, _copy=copy, _interpolate=straight,
        _smooth_rate=lambda alpha: alpha, _refuse_unrouted=refuse, _OUT=(0, 0, 1),
        straight_path=straight, _requires_python_animation=requires,
        _point_free_family_ids=lambda root: {
            id(member) for member in root.get_family()
            if not len(member.data["point"])
        },
    )
    # Only the transform protocol: the subsystem protocols `install` layers
    # on top need their own classes and are covered by
    # scripts/test_animation_semantics_installer.py.
    protocol.install(native, subsystems=False)
    return native


def excursion(start, end, alpha):
    return (1 - alpha) * start + alpha * end + np.array([0, 12 * alpha * (1 - alpha), 0])


def install_production_matching_locks(native):
    bootstrap = SOURCE.parent.parent / "manimlib_bootstrap.py"
    tree = ast.parse(bootstrap.read_text())
    owner = next(node for node in tree.body if isinstance(node, ast.ClassDef) and node.name == "Mobject")
    methods = [node for node in owner.body if isinstance(node, ast.FunctionDef)
               and node.name in ("lock_data", "lock_uniforms", "lock_matching_data", "unlock_data")]
    helpers = [node for node in tree.body if isinstance(node, ast.FunctionDef)
               and node.name in ("_arrays_match", "_array_is_constant")]
    scope = {"_np": np, "_listify": lambda value: value}
    exec(compile(ast.Module(body=helpers + methods, type_ignores=[]), str(bootstrap), "exec"), scope)  # ubs:ignore[py.security.eval-exec-usage,py.eval-exec] -- only named helper/method ASTs from this repository's checked-in bootstrap fixture.
    for method in methods:
        setattr(native.Mobject, method.name, scope[method.name])


class TransformPathProtocolTests(unittest.TestCase):
    def test_omitted_path_and_rate_keep_their_installed_bindings(self):
        native = fixture()
        start, end = native.Mobject(), native.Mobject((2, 4, 0))
        original_path, original_rate = native.straight_path, native._smooth_rate
        native.straight_path = excursion
        native.smooth = lambda alpha: 0.0
        actual = native.Mobject()
        actual.interpolate(start, end, .5)
        np.testing.assert_array_equal(actual.data["point"],
                                      original_path(start.data["point"], end.data["point"], .5))
        self.assertIs(native.Animation(actual).rate_func, original_rate)
        explicit = native.Mobject()
        explicit.interpolate(start, end, .5, path_func=excursion)
        np.testing.assert_array_equal(explicit.data["point"],
                                      excursion(start.data["point"], end.data["point"], .5))

    def setUp(self):
        self.n = fixture()
        self.source = self.n.Mobject()
        self.target = self.n.Mobject((4, 0, 0))

    def test_authored_path_constructor_and_dispatch(self):
        animation = self.n.Transform(self.source, self.target, path_func=excursion)
        self.assertIs(animation.path_func, excursion)
        self.assertTrue(self.n._requires_python_animation(animation))

    def test_point_free_family_contract_in_fixture(self):
        empty = self.n.Mobject()
        empty.data = empty.data[:0].copy()
        self.assertEqual(self.n._point_free_family_ids(empty), {id(empty)})
        self.assertEqual(self.n._point_free_family_ids(self.source), set())
        empty._set_point_free_anchor((1, 2, 3))
        self.assertEqual(empty.point_free_anchor, (1, 2, 3))

    def test_point_free_defaults_interpolate_without_fabricated_path_points(self):
        source, target = self.source, self.target
        for mob in (source, target):
            mob.data = mob.data[:0].copy()
        source._style_data()["rgba"] = [1., 0., 0., .25]
        target._style_data()["rgba"] = [0., 0., 1., .75]
        before = source.copy()
        calls = []
        def path(a, b, alpha):
            calls.append(a.shape)
            return (1 - alpha) * a + alpha * b
        source.interpolate(before, target, .5, path)
        np.testing.assert_array_equal(source._style_data()["rgba"], [[.5, 0., .5, .5]])
        np.testing.assert_array_equal(before._style_data()["rgba"], [[1., 0., 0., .25]])
        self.assertEqual(calls, [(3, 3)])  # Only the real point-free bounding box.
        self.assertEqual(len(source.data), 0)
        source.locked_data_keys.add("rgba")
        source.interpolate(before, target, 1.)
        np.testing.assert_array_equal(source._style_data()["rgba"], [[.5, 0., .5, .5]])

    def test_production_matching_locks_compare_point_free_style_defaults(self):
        install_production_matching_locks(self.n)
        source, target = self.source, self.target
        for mob in (source, target):
            mob.data = mob.data[:0].copy()
        source._style_data()["rgba"] = [1., 0., 0., .25]
        target._style_data()["rgba"] = [0., 0., 1., .75]
        animation = self.n.Transform(source, target)
        animation.begin()
        self.assertNotIn("rgba", source.locked_data_keys)
        animation.interpolate(.5)
        np.testing.assert_array_equal(source._style_data()["rgba"], [[.5, 0., .5, .5]])
        animation.finish()
        np.testing.assert_array_equal(source._style_data()["rgba"], [[0., 0., 1., .75]])

    def test_matching_locks_refresh_after_late_target_view_writes(self):
        install_production_matching_locks(self.n)
        source = self.n.Mobject()
        source.data["rgba"] = [1., 0., 0., 1.]
        target = source.copy()
        animation = self.n.Transform(source, target)
        animation.begin()
        self.assertIs(animation.target_copy, target)
        self.assertIn("point", source.locked_data_keys)
        view = target.data
        view["point"] = [4., 2., 0.]
        view["rgba"] = [0., 0., 1., .5]
        target.uniforms["opacity"] = .25
        animation.interpolate(.5)
        np.testing.assert_array_equal(source.data["point"], [[2., 1., 0.]])
        np.testing.assert_array_equal(source.data["rgba"], [[.5, 0., .5, .75]])
        self.assertEqual(source.uniforms["opacity"], .625)
        animation.finish()
        np.testing.assert_array_equal(source.data, target.data)
        self.assertEqual(source.uniforms["opacity"], .25)
        self.assertIsNone(source._fmn_automatic_matching_locks)

    def test_matching_locks_refresh_source_and_equal_endpoint_writes(self):
        install_production_matching_locks(self.n)
        for change_endpoints in (False, True):
            with self.subTest(change_endpoints=change_endpoints):
                source = self.n.Mobject()
                target = source.copy()
                animation = self.n.Transform(source, target)
                animation.begin()
                if change_endpoints:
                    for endpoint in (animation.starting_mobject, target):
                        endpoint.data["point"] = [6., 0., 0.]
                    expected = [[6., 0., 0.]]
                else:
                    source.data["point"] = [6., 0., 0.]
                    expected = [[0., 0., 0.]]
                animation.interpolate(.5)
                np.testing.assert_array_equal(source.data["point"], expected)
                animation.finish()

    def test_matching_locks_refresh_point_free_defaults(self):
        install_production_matching_locks(self.n)
        source = self.n.Mobject()
        source.data = source.data[:0].copy()
        source._style_data()["rgba"] = [1., 0., 0., .25]
        target = source.copy()
        animation = self.n.Transform(source, target)
        animation.begin()
        self.assertIn("rgba", source.locked_data_keys)
        target._style_data()["rgba"] = [0., 0., 1., .75]
        animation.interpolate(.5)
        np.testing.assert_array_equal(source._style_data()["rgba"], [[.5, 0., .5, .5]])
        self.assertEqual(len(source.data), 0)
        animation.finish()
        np.testing.assert_array_equal(source._style_data()["rgba"], [[0., 0., 1., .75]])

    def test_constant_columns_refresh_after_nonfirst_row_changes(self):
        install_production_matching_locks(self.n)
        source = self.n.Mobject()
        source.data = np.repeat(source.data, 3)
        target = source.copy()
        target.data["rgba"] = [0., 0., 1., 1.]
        animation = self.n.Transform(source, target)
        animation.begin()
        self.assertIn("rgba", source.const_data_keys)
        target.data["rgba"][1] = [1., 0., 0., .5]
        animation.interpolate(.5)
        np.testing.assert_array_equal(source.data["rgba"],
                                      [[0., 0., .5, .5], [.5, 0., 0., .25], [0., 0., .5, .5]])
        animation.finish()
        np.testing.assert_array_equal(source.data, target.data)

    def test_matching_locks_preserve_explicit_locks_before_and_after_begin(self):
        install_production_matching_locks(self.n)
        for lock_before in (False, True):
            with self.subTest(lock_before=lock_before):
                source = self.n.Mobject()
                target = source.copy()
                target.data["point"] = [4., 0., 0.] if lock_before else [0., 0., 0.]
                target.uniforms["opacity"] = .25 if lock_before else 1.
                animation = self.n.Transform(source, target)
                if lock_before:
                    source.lock_data(["point"])
                    source.lock_uniforms(["opacity"])
                animation.begin()
                if not lock_before:
                    source.lock_data(["point"])
                    source.lock_uniforms(["opacity"])
                    target.data["point"] = [4., 0., 0.]
                    target.uniforms["opacity"] = .25
                target.data["rgba"] = [1., 0., 0., 1.]
                animation.interpolate(.5)
                np.testing.assert_array_equal(source.data["point"], [[0., 0., 0.]])
                np.testing.assert_array_equal(source.data["rgba"], [[.5, 0., 0., .5]])
                self.assertEqual(source.uniforms["opacity"], 1.)
                animation.finish()
                self.assertIsNone(source._fmn_automatic_matching_locks)

    def test_copied_automatic_locks_do_not_become_manual_locks(self):
        install_production_matching_locks(self.n)
        source = self.n.Mobject()
        first = self.n.Transform(source, source.copy())
        first.begin()
        copied = source.copy()
        target = copied.copy()
        target.data["point"] = [4., 0., 0.]
        second = self.n.Transform(copied, target)
        second.begin()
        second.interpolate(.5)
        np.testing.assert_array_equal(copied.data["point"], [[2., 0., 0.]])
        first.interpolate(.5)
        np.testing.assert_array_equal(source.data["point"], [[0., 0., 0.]])
        second.finish()
        first.finish()

    def test_copied_automatic_locks_do_not_hide_authored_closed_path(self):
        install_production_matching_locks(self.n)
        source = self.n.Mobject()
        first = self.n.Transform(source, source.copy())
        first.begin()
        # Match production's shallow extra attributes and independent records.
        copied = copy.copy(source)
        copied.data = source.data.copy()
        copied.uniforms = copy.deepcopy(source.uniforms)
        closed = self.n.Transform(copied, copied.copy(), path_func=excursion)
        closed.begin()
        self.assertIn("point", source.locked_data_keys)
        closed.interpolate(.5)
        np.testing.assert_array_equal(copied.data["point"], [[0., 3., 0.]])
        np.testing.assert_array_equal(source.data["point"], [[0., 0., 0.]])
        closed.finish()
        first.finish()

    def test_authored_path_assigned_after_begin_releases_matching_points(self):
        install_production_matching_locks(self.n)
        source = self.n.Mobject()
        animation = self.n.Transform(source, source.copy())
        animation.begin()
        animation.path_func = excursion
        animation.interpolate(.5)
        np.testing.assert_array_equal(source.data["point"], [[0., 3., 0.]])
        animation.finish()

    def test_direct_authored_path_receives_every_constant_point_row(self):
        install_production_matching_locks(self.n)
        for endpoint in (0., 4.):
            with self.subTest(endpoint=endpoint):
                source = self.n.Mobject()
                source.data = np.repeat(source.data, 3)
                target = source.copy()
                target.data["point"] = [endpoint, 0., 0.]
                animation = self.n.Transform(source, target)
                animation.begin()
                calls = []
                def path(a, b, alpha):
                    calls.append(a.shape)
                    return excursion(a, b, alpha)
                source.interpolate(animation.starting_mobject, target, .5, path_func=path)
                self.assertEqual(calls, [(3, 3)])
                np.testing.assert_array_equal(source.data["point"],
                                              [[endpoint / 2, 3., 0.]] * 3)
                animation.finish()


    def test_matching_locks_survive_scene_state_projection(self):
        install_production_matching_locks(self.n)
        path = SOURCE.parent.parent / "fmn_python/scene_attributes.py"
        spec = importlib.util.spec_from_file_location("matching_lock_scene_attributes", path)
        attributes = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(attributes)
        source = self.n.Mobject()
        target = source.copy()
        animation = self.n.Transform(source, target)
        animation.begin()
        snapshot = attributes.capture([source], np)
        names = ("locked_data_keys", "const_data_keys", "locked_uniform_keys")
        locks = {name: set(getattr(source, name)) for name in names}
        source.unlock_data()
        # SceneState restores the lock projections independently before
        # restoring arbitrary attributes with this production adapter.
        for name, values in locks.items():
            setattr(source, name, set(values))
        attributes.restore([source], attributes.prepare_restore(snapshot, np, [source]))
        target.data["point"] = [6., 0., 0.]
        target.uniforms["opacity"] = .25
        animation.interpolate(.5)
        np.testing.assert_array_equal(source.data["point"], [[3., 0., 0.]])
        self.assertEqual(source.uniforms["opacity"], .625)
        animation.finish()


    def test_analytic_midpoint_and_nonpoint_fields(self):
        self.target.data["rgba"] = 1
        self.target.uniforms["opacity"] = 0.25
        animation = self.n.Transform(self.source, self.target, path_func=excursion)
        animation.begin()
        animation.interpolate(0.5)
        np.testing.assert_allclose(self.source.data["point"], [[2, 3, 0]])
        np.testing.assert_allclose(self.source.data["rgba"], [[0.5] * 4])
        self.assertEqual(self.source.uniforms["opacity"], 0.625)
        animation.finish()
        np.testing.assert_allclose(self.source.data["point"], [[4, 0, 0]])
        self.assertFalse(self.source.animating)

    def test_closed_excursion_does_not_lock_equal_endpoints(self):
        animation = self.n.Transform(self.source, self.source.copy(), path_func=excursion)
        animation.begin()
        animation.interpolate(0.5)
        np.testing.assert_allclose(self.source.data["point"], [[0, 3, 0]])
        self.assertEqual(self.source.lock_calls, 0)
        animation.finish()
        np.testing.assert_allclose(self.source.data["point"], [[0, 0, 0]])

    def test_target_updater_keeps_initially_equal_geometry_and_style_live(self):
        target = self.source.copy()
        target.has_updaters = lambda: True
        def update(dt):
            target.data["point"][:, 0] += dt
            target.data["rgba"][:, 3] += dt
        target.update = update
        animation = self.n.Transform(self.source, target, rate_func=lambda t: t)
        animation.begin()
        self.assertEqual(self.source.lock_calls, 0)
        animation.update_mobjects(.5)
        animation.interpolate(.5)
        np.testing.assert_allclose(self.source.data["point"], [[.25, 0, 0]])
        np.testing.assert_allclose(self.source.data["rgba"], [[0, 0, 0, .25]])

    def test_authored_starting_copy_updater_prevents_matching_locks(self):
        class Authored(self.n.Transform):
            def create_starting_mobject(self):
                start = super().create_starting_mobject()
                start.has_updaters = lambda: True
                def update(dt):
                    start.data["point"][:, 0] += dt
                start.update = update
                return start
        animation = Authored(self.source, self.source.copy(), rate_func=lambda t: t)
        animation.begin()
        self.assertEqual(self.source.lock_calls, 0)
        animation.update_mobjects(.5)
        animation.interpolate(.5)
        np.testing.assert_allclose(self.source.data["point"], [[.25, 0, 0]])

    def test_target_updater_does_not_clear_explicit_user_locks(self):
        self.source.locked_data_keys.add("point")
        target = self.source.copy()
        target.has_updaters = lambda: True
        animation = self.n.Transform(self.source, target, rate_func=lambda t: t)
        animation.begin()
        self.assertEqual(self.source.lock_calls, 0)
        target.data["point"][:, 0] = 2
        animation.interpolate(.5)
        np.testing.assert_allclose(self.source.data["point"], [[0, 0, 0]])
        self.assertIn("point", self.source.locked_data_keys)

    def test_explicit_user_lock_is_not_removed_at_begin(self):
        self.source.locked_data_keys.add("point")
        animation = self.n.Transform(self.source, self.target, path_func=excursion)
        animation.begin()
        animation.interpolate(0.5)
        np.testing.assert_allclose(self.source.data["point"], [[0, 0, 0]])
        self.assertIn("point", self.source.locked_data_keys)

    def test_default_and_native_factory_keep_native_route(self):
        for path in (None, self.n.straight_path):
            animation = self.n.Transform(self.source, self.target, path_func=path)
            self.assertIs(animation.path_func, self.n.straight_path)
            self.assertIs(animation.rate_func, self.n._smooth_rate)
            self.assertFalse(self.n._requires_python_animation(animation))
            animation.begin()
            self.assertEqual(self.source.lock_calls, 1)
            animation.finish()
            self.source.lock_calls = 0

    def test_constructor_resolves_default_path_without_authored_setup(self):
        calls = []
        class Authored(self.n.Transform):
            def init_path_func(self):
                calls.append("path")
                self.path_func = excursion
            def create_target(self):
                calls.append("target")
                return super().create_target()
        animation = Authored(self.source, self.target)
        self.assertIs(animation.path_func, self.n.straight_path)
        self.assertEqual(calls, [])
        np.testing.assert_allclose(animation.path_func(self.source.data["point"],
                                                       self.target.data["point"], .25),
                                   [[1., 0., 0.]])
        animation.begin()
        self.assertEqual(calls, ["path", "target"])
        self.assertIs(animation.path_func, excursion)
        self.assertIsInstance(animation.get_all_mobjects(), list)
        self.assertEqual(animation.get_all_mobjects(), [self.source,
                         animation.starting_mobject, self.target, animation.target_copy])

    def test_native_arc_metadata_is_preserved(self):
        def arc(start, end, alpha):
            raise AssertionError("native arc factory must not be sampled by construction")
        arc._fmn_path_arc = 1.5
        arc._fmn_path_axis = (1, 0, 0)
        animation = self.n.Transform(self.source, self.target, path_func=arc)
        self.assertEqual(animation.path_arc, 1.5)
        self.assertEqual(animation.path_arc_axis, (1, 0, 0))
        self.assertFalse(self.n._requires_python_animation(animation))

    def test_live_path_assignment_changes_dispatch(self):
        animation = self.n.Transform(self.source, self.target)
        animation.path_func = excursion
        self.assertTrue(self.n._requires_python_animation(animation))
        animation.path_func = self.n.straight_path
        self.assertFalse(self.n._requires_python_animation(animation))

    def test_noncallable_path_is_rejected(self):
        for value in (1, "path", object()):
            with self.assertRaisesRegex(TypeError, "path_func must be callable"):
                self.n.Transform(self.source, self.target, path_func=value)

    def test_targetless_native_transforms_remain_explicitly_unsupported(self):
        class Swap(self.n.Transform):
            _target_attr = None
        with self.assertRaisesRegex(NotImplementedError, "path_func"):
            Swap(self.source, path_func=excursion)

    def test_camera_path_refuses_instead_of_silently_using_pose_lerp(self):
        frame = self.n.CameraFrame()
        # d65d47aa (fm-5wq.4.143) runs authored camera paths through the
        # camera choreography callback, so construction accepts one. The
        # native endpoint-only lowering still refuses it rather than lerp.
        authored = self.n.Transform(frame, frame.copy(), path_func=excursion)
        self.assertTrue(self.n._requires_python_animation(authored))
        with self.assertRaisesRegex(NotImplementedError, "camera track"):
            authored._native_target()
        animation = self.n.Transform(frame, frame.copy())
        self.assertIs(animation._native_target(), animation.target_mobject)
        animation.path_func = excursion
        with self.assertRaisesRegex(NotImplementedError, "camera track"):
            animation._native_target()

    def test_camera_authored_hooks_refuse_at_camera_lowering(self):
        class CameraHook(self.n.Transform):
            def get_sub_alpha(self, alpha, index, count):
                return 0.25
        frame = self.n.CameraFrame()
        with self.assertRaisesRegex(NotImplementedError, "camera track"):
            CameraHook(frame, frame.copy())._native_target()

    def test_replacement_and_copy_keep_source_and_target_identity(self):
        replacement = self.n.ReplacementTransform(self.source, self.target, path_func=excursion)
        self.assertTrue(self.n._requires_python_animation(replacement))
        copied = self.n.TransformFromCopy(self.source, self.target, path_func=excursion)
        self.assertIsNot(copied.mobject, self.source)
        self.assertIs(copied.target_mobject, self.target)
        copied.begin()
        copied.interpolate(0.5)
        np.testing.assert_allclose(copied.mobject.data["point"], [[2, 3, 0]])
        np.testing.assert_allclose(self.source.data["point"], [[0, 0, 0]])

    def test_rate_and_time_span_are_applied_before_path(self):
        animation = self.n.Transform(self.source, self.target, path_func=excursion,
                                     run_time=2, time_span=(0.5, 1.5),
                                     rate_func=lambda alpha: alpha * alpha)
        animation.begin()
        animation.interpolate(0.5)
        np.testing.assert_allclose(self.source.data["point"], [[1, 2.25, 0]])

    def test_path_exception_propagates_unchanged(self):
        error = RuntimeError("authored path failed")
        def broken(start, end, alpha):
            if alpha > 0:
                raise error
            return start
        animation = self.n.Transform(self.source, self.target, path_func=broken)
        animation.begin()
        with self.assertRaises(RuntimeError) as caught:
            animation.interpolate(0.5)
        self.assertIs(caught.exception, error)

    def test_authored_additional_hooks_select_callback_route(self):
        for name in (
            "create_target", "create_starting_mobject", "init_path_func",
            "check_target_mobject_validity", "get_all_mobjects",
            "get_all_families_zipped", "get_all_mobjects_to_update",
            "get_sub_alpha", "time_spanned_alpha",
        ):
            with self.subTest(hook=name):
                original = getattr(self.n.Transform, name)
                def authored(self, *args, _original=original):
                    return _original(self, *args)
                custom = type("AuthoredTransform", (self.n.Transform,), {name: authored})
                animation = custom(self.source, self.target)
                self.assertTrue(self.n._requires_python_animation(animation))

    def test_starting_state_override_is_used_by_shared_lifecycle(self):
        class FromLeft(self.n.Transform):
            def create_starting_mobject(self):
                start = self.mobject.copy()
                start.data["point"] += [-2, 0, 0]
                return start
        animation = FromLeft(self.source, self.target)
        self.assertTrue(self.n._requires_python_animation(animation))
        animation.begin()
        animation.interpolate(0.5)
        np.testing.assert_allclose(self.source.data["point"], [[1, 0, 0]])

    def test_path_initialized_by_override_is_not_endpoint_locked(self):
        class ClosedPath(self.n.Transform):
            def init_path_func(self):
                self.path_func = excursion
        animation = ClosedPath(self.source, self.source.copy())
        self.assertTrue(self.n._requires_python_animation(animation))
        animation.begin()
        animation.interpolate(0.5)
        np.testing.assert_allclose(self.source.data["point"], [[0, 3, 0]])
        self.assertEqual(self.source.lock_calls, 0)

    def test_shipped_specialization_and_unmodified_subclass_stay_native(self):
        class OrdinaryGrow(self.n.GrowFromPoint):
            pass
        for cls in (self.n.GrowFromPoint, OrdinaryGrow):
            self.assertFalse(self.n._requires_python_animation(cls(self.source, self.target)))

    def test_override_of_shipped_specialization_selects_callback_route(self):
        class CustomGrow(self.n.GrowFromPoint):
            def create_starting_mobject(self):
                return self.mobject.copy()
        self.assertTrue(self.n._requires_python_animation(CustomGrow(self.source, self.target)))

    def test_instance_and_class_monkeypatches_are_not_cached_away(self):
        animation = self.n.Transform(self.source, self.target)
        animation.get_sub_alpha = lambda alpha, index, count: 0.25
        self.assertTrue(self.n._requires_python_animation(animation))
        del animation.get_sub_alpha
        self.assertFalse(self.n._requires_python_animation(animation))
        self.n.Transform.get_sub_alpha = lambda self, alpha, index, count: 0.25
        self.assertTrue(self.n._requires_python_animation(animation))

    def test_multiple_inheritance_respects_python_mro(self):
        class TimingMixin:
            def get_sub_alpha(self, alpha, index, count):
                return 0.25
        class MixinFirst(TimingMixin, self.n.GrowFromPoint):
            pass
        class NativeFirst(self.n.GrowFromPoint, TimingMixin):
            pass
        self.assertTrue(self.n._requires_python_animation(MixinFirst(self.source, self.target)))
        self.assertFalse(self.n._requires_python_animation(NativeFirst(self.source, self.target)))

    def test_installer_is_idempotent_and_module_local(self):
        constructor = self.n.Transform.__init__
        dispatcher = self.n._requires_python_animation
        protocol.install(self.n, subsystems=False)
        self.assertIs(self.n.Transform.__init__, constructor)
        self.assertIs(self.n._requires_python_animation, dispatcher)
        second = fixture()
        self.assertIsNot(second.Transform.__init__, constructor)
        self.assertTrue(self.n._requires_python_animation(
            self.n.Transform(self.source, self.target, path_func=excursion)))


if __name__ == "__main__":
    unittest.main()
