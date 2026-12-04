"""Shipping color adapters and stroke bodies over explicit record doubles.

The native record owner and hex parser are doubled here. Gradient resizing,
family traversal, color conversion, stroke publication, and the new callable
adapter execute their production Python code. Native rendering is covered by
the separate ProportionalColorTests acceptance suite.
"""
from __future__ import annotations

import ast
import copy
import importlib.util
from pathlib import Path
import sys
from types import ModuleType, SimpleNamespace
import unittest
from unittest.mock import patch
import weakref

import numpy as np


PYTHON = Path(__file__).resolve().parents[1] / "python"
PACKAGE = "_fmn_proportional_color_protocol"
package = ModuleType(PACKAGE)
package.__path__ = [str(PYTHON / "fmn_python")]
sys.modules[PACKAGE] = package
spec = importlib.util.spec_from_file_location(
    PACKAGE + ".functional_color", PYTHON / "fmn_python/functional_color.py",
)
adapter = importlib.util.module_from_spec(spec)
spec.loader.exec_module(adapter)
copy_spec = importlib.util.spec_from_file_location(
    PACKAGE + ".copying", PYTHON / "fmn_python/copying.py",
)
copying = importlib.util.module_from_spec(copy_spec)
copy_spec.loader.exec_module(copying)

BOOTSTRAP = PYTHON / "manimlib_bootstrap.py"
tree = ast.parse(BOOTSTRAP.read_text(encoding="utf-8"))
definitions = {node.name: node for node in tree.body
               if isinstance(node, (ast.FunctionDef, ast.ClassDef))}


def production_body(owner, name, namespace):
    node = next(node for node in definitions[owner].body
                if isinstance(node, ast.FunctionDef) and node.name == name)
    exec(compile(ast.Module(body=[node], type_ignores=[]), str(BOOTSTRAP), "exec"), namespace)
    return namespace.pop(name)


def environment():
    class Mobject:
        def __init__(self, count=0, *children):
            self.submobjects = list(children)
            dtype = [("point", "f4", 3), ("stroke_rgba", "f4", 4),
                     ("fill_rgba", "f4", 4), ("stroke_width", "f4", 1)]
            self.data = np.zeros(count, dtype=dtype)
            self._data_defaults = np.ones(1, dtype=dtype)
            self.data["point"][:, 0] = np.arange(count)
            for rows in (self.data, self._data_defaults):
                rows["stroke_rgba"] = [.2, .3, .4, .6]
                rows["fill_rgba"] = [.7, .8, .9, .5]
                rows["stroke_width"] = 7

        def get_points(self):
            return self.data["point"]

        def get_num_points(self):
            return len(self.get_points())

        def n_records(self):
            return len(self.data)

        def has_points(self):
            return bool(self.n_records())

        def get_family(self, recurse=True):
            return namespace["_family_preorder"](self) if recurse else [self]

        @staticmethod
        def _hex_to_rgb(value):
            if not isinstance(value, str) or len(value) != 7 or not value.startswith("#"):
                raise ValueError("test native hex parser requires #rrggbb")
            return [int(value[i:i + 2], 16) / 255 for i in (1, 3, 5)]

    class VMobject(Mobject):
        pass

    namespace = {"_np": np, "_BridgeMobject": Mobject, "Mobject": Mobject,
                 "VMobject": VMobject, "_FamilyCycleError": ValueError,
                 "_uses_native_style_access": lambda mob: False}
    helpers = ("_listify", "_array_is_constant", "_resize_with_interpolation",
               "_ColorValue", "_color_to_rgb", "_family_preorder", "_try_fill_scalar_style")
    exec(compile(ast.Module(body=[definitions[name] for name in helpers], type_ignores=[]),
                 str(BOOTSTRAP), "exec"), namespace)
    for name in ("_style_data", "set_rgba_array", "set_rgba_array_by_color"):
        setattr(Mobject, name, production_body("Mobject", name, namespace))
    VMobject.set_stroke = production_body("VMobject", "set_stroke", namespace)
    copying._install_family_preorder(namespace)
    native = SimpleNamespace(**namespace)
    adapter.install_functional_color(native)
    return native


class ProportionalColorProtocolTests(unittest.TestCase):
    def test_samples_receiver_in_endpoint_order_and_preserves_other_lanes(self):
        native = environment()
        obj = native.VMobject(3)
        before, calls = obj.data.copy(), []
        self.assertIs(obj.set_color_by_proportion(
            lambda a: calls.append(float(a)) or [a, 0, 1 - a]), obj)
        self.assertEqual(calls, [0., .5, 1.])
        np.testing.assert_array_equal(obj.data["stroke_rgba"][:, :3],
                                      [[0, 0, 1], [.5, 0, .5], [1, 0, 0]])
        for name in ("point", "fill_rgba", "stroke_width"):
            np.testing.assert_array_equal(obj.data[name], before[name])
        np.testing.assert_array_equal(obj.data["stroke_rgba"][:, 3], before["stroke_rgba"][:, 3])

    def test_single_receiver_sample_is_zero_and_still_styles_descendants(self):
        native = environment()
        child, calls = native.VMobject(5), []
        obj = native.VMobject(1, child)
        obj.set_color_by_proportion(lambda a: calls.append(float(a)) or "#ff0000")
        self.assertEqual(calls, [0.])
        np.testing.assert_array_equal(child.data["stroke_rgba"][:, :3], np.tile([1, 0, 0], (5, 1)))

    def test_empty_receiver_skips_callbacks_and_keeps_family_defaults(self):
        native = environment()
        child = native.VMobject(3)
        obj = native.VMobject(0, child)
        rows, defaults = child.data.copy(), obj._data_defaults.copy()
        self.assertIs(obj.set_color_by_proportion(lambda a: self.fail("empty receiver sampled")), obj)
        np.testing.assert_array_equal(child.data, rows)
        np.testing.assert_array_equal(obj._data_defaults, defaults)

    def test_one_authored_stroke_call_forwards_the_receiver_gradient_to_shared_family(self):
        native, calls = environment(), []

        class Authored(native.VMobject):
            def set_stroke(self, **kwargs):
                calls.append(kwargs)
                return super().set_stroke(**kwargs)

        shared = native.VMobject(5)
        obj = Authored(3, native.VMobject(0, shared), native.VMobject(1, shared))
        samples = []
        obj.set_color_by_proportion(lambda a: samples.append(float(a)) or [a, 1 - a, 0])
        self.assertEqual(samples, [0., .5, 1.])
        self.assertEqual(len(calls), 1)
        self.assertEqual(set(calls[0]), {"color"})
        np.testing.assert_array_equal(shared.data["stroke_rgba"][:, 0], np.linspace(0, 1, 5))

    def test_color_objects_and_numeric_rgba_keep_existing_stroke_alpha(self):
        native = environment()
        obj = native.VMobject(3)
        getter_calls = []

        class Color:
            def get_rgb(self):
                getter_calls.append(1)
                return [.2, .4, .6]

        values = iter((Color(), "#ff0000", [0, 1, 0, .01]))
        obj.set_color_by_proportion(lambda a: next(values))
        self.assertEqual(getter_calls, [1])
        np.testing.assert_allclose(obj.data["stroke_rgba"],
                                   [[.2, .4, .6, .6], [1, 0, 0, .6], [0, 1, 0, .6]])

    def test_each_mutable_color_is_frozen_before_the_next_callback(self):
        native = environment()
        obj, value = native.VMobject(5), np.zeros(3)

        def field(alpha):
            value[:] = [alpha, 1 - alpha, .125]
            return value

        obj.set_color_by_proportion(field)
        value[:] = 99
        np.testing.assert_array_equal(obj.data["stroke_rgba"][:, 0], np.linspace(0, 1, 5))

    def test_existing_resolver_keeps_precision_until_final_record_conversion(self):
        native = environment()
        child, expected_child = native.VMobject(7), native.VMobject(7)
        obj, expected = native.VMobject(3, child), native.VMobject(3, expected_child)
        colors = [[.123456789123, .314159265359, .765432198765],
                  [.918273645546, .271828182846, .333333331],
                  [.123123123123, .987987987987, .141421356237]]
        expected.set_stroke(color=colors)
        values = iter(colors)
        obj.set_color_by_proportion(lambda a: next(values))
        np.testing.assert_array_equal(obj.data, expected.data)
        np.testing.assert_array_equal(child.data, expected_child.data)

    def test_bad_colors_fail_before_any_family_paint_is_published(self):
        native = environment()
        invalid = (None, {}, 1, [1, 2], [[1, 0, 0]], ["red", 0, 0],
                   [np.nan, 0, 0], [np.inf, 0, 0], [1e200, 0, 0],
                   [1j, 0, 0], np.array([1j, 0, 0]), "invalid color")
        for value in invalid:
            with self.subTest(value=repr(value)):
                child = native.VMobject(5)
                obj = native.VMobject(3, child)
                before = [mob.data.copy() for mob in (obj, child)]
                outputs = iter(([0, 1, 0], value, [1, 0, 0]))
                with self.assertRaises((TypeError, ValueError)):
                    obj.set_color_by_proportion(lambda a: next(outputs))
                for mob, rows in zip((obj, child), before):
                    np.testing.assert_array_equal(mob.data, rows)
                obj.set_color_by_proportion(lambda a: [0, 0, 1])

    def test_late_callback_failure_and_cancellation_release_family_ownership(self):
        native = environment()
        for error in (LookupError("late sample"), KeyboardInterrupt("cancel color")):
            with self.subTest(error=type(error).__name__):
                child = native.VMobject(5)
                obj, calls = native.VMobject(3, child), []
                before = [mob.data.copy() for mob in (obj, child)]

                def field(a):
                    calls.append(a)
                    if len(calls) == 3:
                        raise error
                    return [1, 0, 0]

                with self.assertRaises(type(error)) as caught:
                    obj.set_color_by_proportion(field)
                self.assertIs(caught.exception, error)
                for mob, rows in zip((obj, child), before):
                    np.testing.assert_array_equal(mob.data, rows)
                obj.set_color_by_proportion(lambda a: [0, 0, 1])

    def test_callback_geometry_paint_and_family_edits_refuse_stale_publication(self):
        native = environment()
        for edit in ("geometry", "stroke", "fill", "defaults", "layout", "family"):
            with self.subTest(edit=edit):
                child, empty = native.VMobject(5), native.VMobject(0)
                obj, saved = native.VMobject(3, child, empty), []

                def field(a):
                    if not saved:
                        if edit == "geometry":
                            child.data["point"] += [0, 1, 0]
                        elif edit in ("stroke", "fill"):
                            child.data[edit + "_rgba"][:] = [0, 0, 1, .25]
                        elif edit == "defaults":
                            empty._data_defaults["stroke_width"][:] = 4
                        elif edit == "layout":
                            child.data = child.data[:3].copy()
                        else:
                            obj.submobjects.append(native.VMobject(1))
                        saved.extend((mob, mob.data.copy(), mob._data_defaults.copy())
                                     for mob in obj.get_family())
                    return [1, 0, 0]

                with self.assertRaisesRegex(RuntimeError, "changed"):
                    obj.set_color_by_proportion(field)
                for mob, rows, defaults in saved:
                    np.testing.assert_array_equal(mob.data, rows)
                    np.testing.assert_array_equal(mob._data_defaults, defaults)

    def test_color_conversion_side_effect_is_checked_after_get_rgb(self):
        native = environment()
        obj = native.VMobject(3)
        before = obj.data.copy()

        class Color:
            def get_rgb(self):
                obj.data["point"][:, 1] = 7
                return [1, 0, 0]

        with self.assertRaisesRegex(RuntimeError, "geometry changed"):
            obj.set_color_by_proportion(lambda a: Color())
        np.testing.assert_array_equal(obj.data["stroke_rgba"], before["stroke_rgba"])
        np.testing.assert_array_equal(obj.data["point"][:, 1], 7)

    def test_proportional_and_existing_callable_fields_share_reentry_exclusion(self):
        native = environment()
        for inner, outer in (("proportion", "proportion"), ("rgb", "proportion"),
                             ("proportion", "rgb")):
            with self.subTest(inner=inner, outer=outer):
                child = native.VMobject(3)
                obj = native.VMobject(3, child)
                before = [mob.data.copy() for mob in (obj, child)]

                def field(value):
                    method = child.set_color_by_proportion if inner == "proportion" else child.set_color_by_rgb_func
                    method(lambda value: [0, 1, 0])
                    return [1, 0, 0]

                method = obj.set_color_by_proportion if outer == "proportion" else obj.set_color_by_rgb_func
                with self.assertRaisesRegex(RuntimeError, "reenter"):
                    method(field)
                for mob, rows in zip((obj, child), before):
                    np.testing.assert_array_equal(mob.data, rows)
                obj.set_color_by_proportion(lambda a: [0, 0, 1])

    def test_copies_inside_callbacks_are_independently_recolorable(self):
        native = environment()
        obj, clones = native.VMobject(3), []

        def field(alpha):
            if not clones:
                clones.append(copy.deepcopy(obj))
                clones[0].set_color_by_proportion(lambda a: [0, 0, 1])
            return [1, 0, 0]

        obj.set_color_by_proportion(field)
        np.testing.assert_array_equal(obj.data["stroke_rgba"][:, :3], np.tile([1, 0, 0], (3, 1)))
        np.testing.assert_array_equal(clones[0].data["stroke_rgba"][:, :3], np.tile([0, 0, 1], (3, 1)))

    def test_private_record_views_are_released_before_callbacks_and_authored_setter(self):
        native, leases, calls, case = environment(), [], [], self

        def assert_released(phase):
            case.assertFalse(any(reference() is not None for reference in leases),
                             "private record view survived into " + phase)
            calls.append(phase)

        class Leased(native.VMobject):
            def get_points(self):
                points = super().get_points()
                leases.append(weakref.ref(points))
                return points

            def _style_data(self):
                data = super()._style_data().view()
                leases.append(weakref.ref(data))
                return data

            def set_stroke(self, **kwargs):
                assert_released("authored setter")
                return super().set_stroke(**kwargs)

        obj = Leased(3, Leased(5))

        def field(alpha):
            assert_released("color callback")
            return [alpha, 0, 1 - alpha]

        obj.set_color_by_proportion(field)
        self.assertEqual(calls, ["color callback"] * 3 + ["authored setter"])

    def test_budget_checks_receiver_and_actual_family_before_callbacks(self):
        native = environment()
        with patch.object(adapter, "_MAX_POINTS", 4):
            for obj in (native.VMobject(5), native.VMobject(3, native.VMobject(3)),
                        native.VMobject(1, *(native.VMobject() for _ in range(4)))):
                before = obj.data.copy()
                with self.assertRaisesRegex(ValueError, "point budget"):
                    obj.set_color_by_proportion(lambda a: self.fail("over-budget field sampled"))
                np.testing.assert_array_equal(obj.data, before)
            native.VMobject(3, native.VMobject(1)).set_color_by_proportion(lambda a: [0, 0, 1])

    def test_malformed_hidden_child_is_refused_before_paint_or_callbacks(self):
        native = environment()

        class HiddenFamily(native.VMobject):
            def get_family(self, recurse=True):
                return [self]

        for bad in ("missing", "shape", "readonly", "empty default"):
            with self.subTest(bad=bad):
                child = native.VMobject(0 if bad == "empty default" else 3)
                obj = HiddenFamily(3, child)
                before = obj.data.copy()
                if bad == "missing":
                    child.data = np.zeros(3, dtype=[("point", "f4", 3)])
                elif bad == "shape":
                    child.data = np.zeros(3, dtype=[("point", "f4", 3), ("stroke_rgba", "f4", 3)])
                elif bad == "readonly":
                    child.data.flags.writeable = False
                else:
                    child._data_defaults = np.zeros(1, dtype=[("point", "f4", 3)])
                with self.assertRaises((TypeError, ValueError)):
                    obj.set_color_by_proportion(lambda a: self.fail("malformed family sampled"))
                np.testing.assert_array_equal(obj.data, before)

    def test_authored_setter_failure_is_visible_and_does_not_leave_a_busy_owner(self):
        native = environment()

        class Authored(native.VMobject):
            fail = True

            def set_stroke(self, **kwargs):
                if self.fail:
                    raise LookupError("authored setter")
                return super().set_stroke(**kwargs)

        obj = Authored(3)
        with self.assertRaisesRegex(LookupError, "authored setter"):
            obj.set_color_by_proportion(lambda a: [1, 0, 0])
        obj.fail = False
        obj.set_color_by_proportion(lambda a: [0, 0, 1])

    def test_non_callable_and_installer_identity(self):
        native = environment()
        method = native.VMobject.set_color_by_proportion
        adapter.install_functional_color(native)
        self.assertIs(native.VMobject.set_color_by_proportion, method)
        self.assertEqual(method.__name__, "set_color_by_proportion")
        self.assertEqual(method.__qualname__, native.VMobject.__qualname__ + ".set_color_by_proportion")
        self.assertFalse(hasattr(native.Mobject, "set_color_by_proportion"))
        for count in (0, 3):
            with self.assertRaisesRegex(TypeError, "callable"):
                native.VMobject(count).set_color_by_proportion(None)


if __name__ == "__main__":
    unittest.main(verbosity=2)
