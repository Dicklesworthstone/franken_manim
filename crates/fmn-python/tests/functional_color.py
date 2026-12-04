"""Actual native record schemas, author callbacks, family failure and pixels."""
from pathlib import Path
import gc
import unittest
import numpy as np
import manimlib as m


class FunctionalColorTests(unittest.TestCase):
    def field(self, points):
        return np.column_stack((.5 + .2 * points[:, 0], .5 + .2 * points[:, 1],
                                np.full(len(points), .25)))

    def test_vector_shapes_write_fill_and_stroke_not_a_missing_rgba_column(self):
        for mob in (m.Square(), m.Circle(), m.Line(m.LEFT, m.RIGHT)):
            points = mob.get_points().copy()
            self.assertIs(mob.set_color_by_rgb_func(self.field, opacity=.4), mob)
            expected = np.column_stack((self.field(points), np.full(len(points), .4)))
            for name in ("fill_rgba", "stroke_rgba"):
                np.testing.assert_allclose(mob.data[name], expected, rtol=1e-6)
            np.testing.assert_array_equal(mob.get_points(), points)

    def test_surface_and_dot_cloud_records_keep_the_native_rgba_lane(self):
        for mob in (m.DotCloud([[0., 0., 0.], [1., 1., 0.]]), m.Sphere(resolution=(3, 3))):
            points = mob.get_points().copy()
            mob.set_color_by_rgb_func(lambda p: [.2, .4, .6], opacity=.7)
            np.testing.assert_allclose(mob.data['rgba'],
                np.tile([.2, .4, .6, .7], (mob.get_num_points(), 1)))
            np.testing.assert_array_equal(mob.get_points(), points)

    def test_point_records_keep_the_existing_rgba_semantics(self):
        mob = m.Point([2., 4., 6.])
        self.assertIs(mob.set_color_by_rgb_func(lambda p: p * .25, opacity=.5), mob)
        np.testing.assert_array_equal(mob.data['rgba'][0], [.5, 1., 1.5, .5])
        mob.set_color_by_rgba_func(lambda p: np.hstack((p * .5, np.ones((len(p), 1)))))
        np.testing.assert_array_equal(mob.data['rgba'][0], [1., 2., 3., 1.])

    def test_empty_groups_skip_callbacks_but_recurse_through_mixed_records(self):
        left, right = m.Point(), m.Square()
        group = m.Group(m.Mobject(), left, m.VGroup(right))
        calls = []
        self.assertIs(group.set_color_by_rgba_func(
            lambda p: calls.append(len(p)) or [1., 0., 0., .5]), group)
        self.assertEqual(calls, [left.get_num_points(), right.get_num_points()])
        np.testing.assert_array_equal(left.data['rgba'], [[1., 0., 0., .5]])
        np.testing.assert_array_equal(right.data['fill_rgba'],
                                      np.tile([1., 0., 0., .5], (right.get_num_points(), 1)))
        calls.clear()
        group.set_color_by_rgb_func(lambda p: calls.append(1), recurse=False)
        self.assertEqual(calls, [])

    def test_late_callback_failure_preserves_the_entire_family_paint(self):
        group = m.VGroup(m.Square(), m.Circle())
        saved = [mob.data.copy() for mob in group]
        calls = []
        error = LookupError('second field failed')
        def field(points):
            calls.append(len(points))
            if len(calls) == 2:
                raise error
            return [0., 1., 0.]
        with self.assertRaises(LookupError) as caught:
            group.set_color_by_rgb_func(field)
        self.assertIs(caught.exception, error)
        for mob, before in zip(group, saved):
            np.testing.assert_array_equal(mob.data, before)
        group.set_color_by_rgb_func(lambda p: [0., 0., 1.])
        self.assertFalse(np.array_equal(group[0].data, saved[0]))

    def test_bad_color_outputs_never_partly_update_records(self):
        mob = m.Square()
        for result in ([[1, 2]], [1j, 0, 0], [np.nan, 0, 0], [np.inf, 0, 0],
                       [1e200, 0, 0], ['red', 0, 0]):
            saved = mob.data.copy()
            with self.subTest(result=result), self.assertRaises((ValueError, TypeError)):
                mob.set_color_by_rgb_func(lambda p: result)
            np.testing.assert_array_equal(mob.data, saved)
        for alpha in (None, np.nan, np.inf, 1j, 1e200):
            with self.subTest(alpha=alpha), self.assertRaises((ValueError, TypeError)):
                mob.set_color_by_rgb_func(lambda p: self.fail('invalid alpha called field'), alpha)

    def test_live_output_alias_is_frozen_before_the_next_callback(self):
        first, second = m.Square(), m.Square()
        group = m.VGroup(first, second)
        values = np.tile([1., 0., 0., .4], (first.get_num_points(), 1))
        calls = []
        def field(points):
            if calls:
                values[:] = [0., 0., 1., 1.]
            calls.append(1)
            return values
        group.set_color_by_rgba_func(field)
        np.testing.assert_allclose(first.data['fill_rgba'], np.tile([1.,0.,0.,.4],(len(values),1)))
        np.testing.assert_allclose(second.data['fill_rgba'], np.tile([0.,0.,1.,1.],(len(values),1)))

    def test_reentrant_family_color_is_refused_then_ownership_is_released(self):
        child, group = m.Square(), m.VGroup()
        group.add(child)
        before = child.data.copy()
        def field(points):
            child.set_color_by_rgb_func(lambda p: [0., 1., 0.])
            return points
        with self.assertRaisesRegex(RuntimeError, 'reenter'):
            group.set_color_by_rgb_func(field)
        np.testing.assert_array_equal(child.data, before)
        child.set_color_by_rgb_func(lambda p: [0., 1., 0.])
        self.assertNotIn('_fmn_functional_color_busy', vars(child))

    def test_callback_geometry_side_effect_is_not_rolled_back_or_recolored(self):
        mob = m.Square()
        points, paint = mob.get_points().copy(), mob.data['fill_rgba'].copy()
        def field(p):
            mob.shift(m.RIGHT)
            return np.zeros_like(p)
        with self.assertRaisesRegex(RuntimeError, 'geometry changed'):
            mob.set_color_by_rgb_func(field)
        np.testing.assert_allclose(mob.get_points(), points + m.RIGHT)
        np.testing.assert_array_equal(mob.data['fill_rgba'], paint)

    def test_bound_records_keep_existing_views_and_scene_identity(self):
        scene, mob = m.Scene(), m.Square()
        scene.add(mob)
        view = mob.data['fill_rgba']
        points = mob.get_points()
        before = points.copy()
        mob.set_color_by_rgb_func(self.field)
        np.testing.assert_allclose(view[:, :3], self.field(before), rtol=1e-6)
        np.testing.assert_array_equal(points, before)
        self.assertIs(scene.mobjects[1], mob)
        view[0, 0] = .1
        self.assertAlmostEqual(mob.data['fill_rgba'][0,0], .1)

    def test_authored_method_override_and_qualified_class_identity_survive(self):
        from manimlib.mobject.mobject import Mobject
        self.assertIs(Mobject, m.Mobject)
        calls = []
        class Custom(m.Square):
            def set_color_by_rgb_func(self, func, opacity=1, recurse=True):
                calls.append(self)
                return super().set_color_by_rgb_func(func, opacity, recurse)
        mob = Custom()
        self.assertIs(mob.set_color_by_rgb_func(self.field), mob)
        self.assertEqual(calls, [mob])

    def test_authored_color_setters_still_receive_native_schema_fields(self):
        calls = []
        class Point(m.Point):
            def set_rgba_array(self, value):
                calls.append((self, "rgba"))
                return super().set_rgba_array(value)
        class Square(m.Square):
            def set_rgba_array(self, value, name="rgba", recurse=False):
                calls.append((self, name))
                return super().set_rgba_array(value, name, recurse)
        point, square = Point(), Square()
        calls.clear()
        m.Group(point, square).set_color_by_rgb_func(lambda p: [0., 1., 0.])
        self.assertEqual(calls, [(point, "rgba"), (square, "fill_rgba"), (square, "stroke_rgba")])

    def test_family_mutation_invalidates_paint_without_rewinding_authored_edits(self):
        child, added = m.Square(), m.Circle()
        group = m.VGroup(child)
        before = child.data.copy()
        def field(points):
            group.add(added)
            return [0., 1., 0.]
        with self.assertRaisesRegex(RuntimeError, 'family changed'):
            group.set_color_by_rgb_func(field)
        self.assertIn(added, group.submobjects)
        np.testing.assert_array_equal(child.data, before)
        group.set_color_by_rgb_func(lambda p: [0., 1., 0.])

    def test_shared_child_is_evaluated_once_in_family_order(self):
        child = m.Square()
        left, right = m.VGroup(child), m.VGroup(child)
        group, calls = m.VGroup(left, right), []
        group.set_color_by_rgb_func(lambda p: calls.append(len(p)) or [1., 0., 0.])
        self.assertEqual(calls, [child.get_num_points()])

    def test_native_stroke_pixels_observe_callable_interior_color(self):
        mob = m.Line(3*m.LEFT, 3*m.RIGHT, stroke_width=80)
        camera = m.Camera()
        camera.reset_pixel_shape(96, 64)
        before = camera.capture_snapshot(mob).pixels()
        mob.set_color_by_rgba_func(lambda p: np.column_stack((
            np.zeros(len(p)), 1-np.abs(p[:,0])/3, np.abs(p[:,0])/3, np.ones(len(p)))))
        after = camera.capture_snapshot(mob).pixels()
        self.assertNotEqual(before, after)
        pixels = np.frombuffer(after, np.uint8).reshape(64,96,4)
        self.assertGreater(int(pixels[:,:,1].sum()), 0)
        self.assertEqual(after, camera.capture_snapshot(mob).pixels())


class ProportionalColorTests(unittest.TestCase):
    def test_receiver_samples_preserve_native_views_and_non_stroke_color_lanes(self):
        from fmn_python.initialization import initialize
        from manimlib.mobject.types.vectorized_mobject import VMobject

        self.assertIs(VMobject, m.VMobject)
        method = m.VMobject.set_color_by_proportion
        initialize(getattr(m, "_native", m))
        self.assertIs(m.VMobject.set_color_by_proportion, method)
        self.assertEqual(method.__qualname__, "VMobject.set_color_by_proportion")
        for obj in (m.Line(m.LEFT, m.RIGHT, stroke_width=9, stroke_opacity=.4),
                    m.Square(fill_opacity=.7, stroke_width=5, stroke_opacity=.6)):
            with self.subTest(kind=type(obj).__name__):
                scene = m.Scene()
                scene.add(obj)
                before, view, calls = obj.data.copy(), obj.data["stroke_rgba"], []
                self.assertIs(obj.set_color_by_proportion(
                    lambda a: calls.append(float(a)) or [a, 0, 1 - a]), obj)
                values = np.linspace(0, 1, obj.get_num_points())
                np.testing.assert_array_equal(calls, values)
                np.testing.assert_allclose(view[:, :3], np.column_stack((values, 0 * values, 1 - values)))
                for name in ("point", "fill_rgba", "stroke_width"):
                    np.testing.assert_array_equal(obj.data[name], before[name])
                np.testing.assert_array_equal(view[:, 3], before["stroke_rgba"][:, 3])
                self.assertIs(obj._scene, scene)

    def test_empty_receiver_is_noop_and_single_point_samples_zero(self):
        child = m.Square()
        group = m.VGroup(child)
        before, defaults = child.data.copy(), group._style_data().copy()
        self.assertIs(group.set_color_by_proportion(lambda a: self.fail("empty root sampled")), group)
        np.testing.assert_array_equal(child.data, before)
        np.testing.assert_array_equal(group._style_data(), defaults)
        point, calls = m.VMobject().set_points([[0., 0., 0.]]), []
        point.add(child)
        point.set_color_by_proportion(lambda a: calls.append(float(a)) or "#ff0000")
        self.assertEqual(calls, [0.])
        for obj in (point, child):
            np.testing.assert_array_equal(obj.data["stroke_rgba"][:, :3],
                                          np.tile([1, 0, 0], (obj.get_num_points(), 1)))

    def test_one_authored_stroke_call_forwards_gradient_to_shared_descendants_and_defaults(self):
        calls = []

        class Line(m.Line):
            def set_stroke(self, *args, **kwargs):
                calls.append((args, kwargs))
                return super().set_stroke(*args, **kwargs)

        shared = m.Square(stroke_opacity=.3, fill_opacity=.6, stroke_width=7)
        left, right = m.VGroup(shared), m.VGroup(shared)
        root = Line(m.LEFT, m.RIGHT).add(left, right)
        before, defaults = shared.data.copy(), left._style_data().copy()
        calls.clear()
        samples = []
        root.set_color_by_proportion(lambda a: samples.append(float(a)) or [a, 1 - a, 0])
        self.assertEqual(len(samples), root.get_num_points())
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][0], ())
        self.assertEqual(set(calls[0][1]), {"color"})
        np.testing.assert_allclose(shared.data["stroke_rgba"][:, 0],
                                   np.linspace(0, 1, shared.get_num_points()))
        np.testing.assert_array_equal(left._style_data()["stroke_rgba"][:, :3], [[0, 1, 0]])
        np.testing.assert_array_equal(left._style_data()["stroke_rgba"][:, 3], defaults["stroke_rgba"][:, 3])
        for name in ("fill_rgba", "stroke_width"):
            np.testing.assert_array_equal(shared.data[name], before[name])

    def test_scalar_colors_use_public_conversion_once_and_freeze_mutable_results(self):
        obj = m.Line(m.LEFT, m.RIGHT, stroke_opacity=.25)
        values, calls = np.zeros(3), []

        class Color:
            def get_rgb(self):
                calls.append(1)
                return values

        def field(alpha):
            values[:] = [alpha, 1 - alpha, .5]
            return Color()

        obj.set_color_by_proportion(field)
        values[:] = 99
        self.assertEqual(len(calls), obj.get_num_points())
        expected = np.linspace(0, 1, obj.get_num_points())
        np.testing.assert_allclose(obj.data["stroke_rgba"][:, 0], expected)
        np.testing.assert_array_equal(obj.data["stroke_rgba"][:, 3], .25)
        obj.set_color_by_proportion(lambda a: m.rgb_to_color([0., 0., 1.]))
        np.testing.assert_array_equal(obj.data["stroke_rgba"][:, :3], np.tile([0, 0, 1], (len(expected), 1)))

    def test_bad_colors_and_late_callback_failure_never_publish_family_prefix(self):
        for invalid in (None, [1, 2], [np.nan, 0, 0], [np.inf, 0, 0],
                        [1e200, 0, 0], np.array([1j, 0, 0])):
            with self.subTest(invalid=repr(invalid)):
                child = m.Square()
                obj = m.Line(m.LEFT, m.RIGHT).add(child)
                before = [member.data.copy() for member in (obj, child)]
                calls = []

                def field(alpha):
                    calls.append(alpha)
                    return [1, 0, 0] if len(calls) == 1 else invalid

                with self.assertRaises((TypeError, ValueError)):
                    obj.set_color_by_proportion(field)
                for member, data in zip((obj, child), before):
                    np.testing.assert_array_equal(member.data, data)
        error, calls = LookupError("last color failed"), []

        def fail(alpha):
            calls.append(alpha)
            if len(calls) == obj.get_num_points():
                raise error
            return [0, 1, 0]

        with self.assertRaises(LookupError) as caught:
            obj.set_color_by_proportion(fail)
        self.assertIs(caught.exception, error)
        for member, data in zip((obj, child), before):
            np.testing.assert_array_equal(member.data, data)
        obj.set_color_by_proportion(lambda a: [0, 0, 1])

    def test_authored_geometry_paint_family_and_color_getter_edits_are_not_overwritten(self):
        for change in ("geometry", "resize", "paint", "family", "color getter"):
            with self.subTest(change=change):
                child = m.Square()
                obj, saved = m.Line(m.LEFT, m.RIGHT).add(child), []

                def edit():
                    if saved:
                        return
                    if change in ("geometry", "color getter"):
                        child.shift(m.UP)
                    elif change == "resize":
                        child.set_points([[0., 0., 0.], [.5, 0., 0.], [1., 0., 0.]])
                    elif change == "paint":
                        child.set_stroke("#0000ff", opacity=.25)
                    else:
                        obj.add(m.Circle())
                    for member in obj.get_family():
                        member.get_points()
                        saved.append((member, member.data.copy()))

                class Color:
                    def get_rgb(self):
                        edit()
                        return [1, 0, 0]

                def field(alpha):
                    if change == "color getter":
                        return Color()
                    edit()
                    return [1, 0, 0]

                with self.assertRaisesRegex(RuntimeError, "changed"):
                    obj.set_color_by_proportion(field)
                for member, data in saved:
                    np.testing.assert_array_equal(member.data, data)

    def test_shared_callable_guard_and_cancellation_release_every_native_owner(self):
        child = m.Square()
        obj = m.Line(m.LEFT, m.RIGHT).add(child)
        before = [member.data.copy() for member in (obj, child)]

        def overlap(alpha):
            child.set_color_by_rgb_func(lambda points: [0, 1, 0])
            return [1, 0, 0]

        with self.assertRaisesRegex(RuntimeError, "reenter"):
            obj.set_color_by_proportion(overlap)
        for member, data in zip((obj, child), before):
            np.testing.assert_array_equal(member.data, data)

        def cancel(alpha):
            raise KeyboardInterrupt("cancel gradient")

        with self.assertRaises(KeyboardInterrupt):
            obj.set_color_by_proportion(cancel)
        child.set_color_by_proportion(lambda a: [0, 0, 1])
        obj.set_color_by_proportion(lambda a: [1, 0, 0])

    def test_native_copy_during_callback_remains_independently_recolorable(self):
        obj, copies = m.Square(), []
        scene = m.Scene()
        scene.add(obj)

        def field(alpha):
            if not copies:
                copies.append(obj.copy())
                copies[0].set_color_by_proportion(lambda a: [0, 0, 1])
            return [1, 0, 0]

        obj.set_color_by_proportion(field)
        for member, color in ((obj, [1, 0, 0]), (copies[0], [0, 0, 1])):
            np.testing.assert_array_equal(member.data["stroke_rgba"][:, :3],
                                          np.tile(color, (member.get_num_points(), 1)))
        self.assertIs(obj._scene, scene)

    def test_native_stroke_pixels_show_the_proportional_interior_gradient(self):
        obj = m.Line(3 * m.LEFT, 3 * m.RIGHT, stroke_width=80)
        camera = m.Camera()
        camera.reset_pixel_shape(96, 64)
        before = camera.capture_snapshot(obj).pixels()
        obj.set_color_by_proportion(lambda a: [a, 1 - abs(2 * a - 1), 1 - a])
        after = camera.capture_snapshot(obj).pixels()
        self.assertNotEqual(before, after)
        pixels = np.frombuffer(after, np.uint8).reshape(64, 96, 4)
        self.assertGreater(int(pixels[:, :, 1].sum()), 0)
        self.assertEqual(after, camera.capture_snapshot(obj).pixels())

    def test_animate_and_live_updaters_use_the_same_proportional_color_method(self):
        obj, scene = m.Line(m.LEFT, m.RIGHT), m.Scene()
        scene.add(obj)
        scene.play(obj.animate.set_color_by_proportion(lambda a: [a, 0, 1 - a]), run_time=.1)
        values = np.linspace(0, 1, obj.get_num_points())
        np.testing.assert_allclose(obj.data["stroke_rgba"][:, 0], values)
        obj.add_updater(lambda current: current.set_color_by_proportion(lambda a: [0, 1, 0]), call=False)
        scene.wait(.1)
        obj.clear_updaters()
        np.testing.assert_array_equal(obj.data["stroke_rgba"][:, :3],
                                      np.tile([0, 1, 0], (obj.get_num_points(), 1)))


ordinary_suite = unittest.defaultTestLoader.loadTestsFromTestCase(FunctionalColorTests)
proportion_suite = unittest.defaultTestLoader.loadTestsFromTestCase(ProportionalColorTests)
assert ordinary_suite.countTestCases() == 15
assert proportion_suite.countTestCases() == 10
suite = proportion_suite if globals().get("_fmn_proportion_only", False) else unittest.TestSuite(
    (ordinary_suite, proportion_suite))
result = unittest.TextTestRunner(verbosity=2).run(suite)
_fmn_proportion_checks = result.testsRun
gc.collect()
if not result.wasSuccessful():
    raise AssertionError('native functional-color acceptance failed')
