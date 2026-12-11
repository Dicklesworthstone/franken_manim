"""Partial undo with shipping family methods and explicit native storage doubles.

These tests exercise Python restore orchestration, not native rendering. The
bootstrap's actual become, alignment, and live child-list methods run here so
an equal-sized replacement family has the same identity behavior as the portal.
"""
import ast
import copy
from pathlib import Path
import unittest
from unittest.mock import patch
import weakref

import numpy as np

from fmn_python.interactive_editing import install_interactive_editing
from fmn_python import scene_attributes
from test_interactive_checkpoints import fixture
from test_scene_state_protocol import Frame, Mob, module


BOOTSTRAP = Path(__file__).resolve().parents[1] / "python/manimlib_bootstrap.py"
syntax = ast.parse(BOOTSTRAP.read_text(encoding="utf-8"))
definitions = [node for node in syntax.body if getattr(node, "name", None) in {
    "_refuse_detached_cycle", "_LiveSubmobjects",
}]
mobject = next(node for node in syntax.body
               if isinstance(node, ast.ClassDef) and node.name == "Mobject")
definitions.extend(node for node in mobject.body if getattr(node, "name", None) in {
    "become", "align_family", "match_updaters",
})
storage = weakref.WeakKeyDictionary()


class StorageMob(Mob):
    """Only native data writes are doubled; graph mutations use live lists."""

    def __init__(self, *children, x=None):
        super().__init__(x=x)
        self.submobjects = production["_LiveSubmobjects"](self)
        self.submobjects.extend(children)

    def _is_bound(self):
        return False

    def get_family(self):
        return module._family([self])

    def _replace_submobjects(self, children):
        storage[self] = tuple(children)

    def _become(self, saved, match_updaters=False):
        # A projection-only repair would leave the native graph stale.
        if tuple(self.submobjects) != storage[self]:
            raise AssertionError("Python and native children disagree")
        self.data = saved.data.copy()
        self.uniforms = copy.deepcopy(saved.uniforms)

    def copy(self):
        saved = super().copy()
        for member in module._family([saved]):
            storage[member] = tuple(member.submobjects)
        return saved


production = {
    "_BridgeMobject": StorageMob,
    "_ForeignStageError": ValueError,
    "_FamilyCycleError": ValueError,
    "CameraFrame": Frame,
    "_weakref": weakref,
    "_np": np,
    "_become_schema_compatible": lambda a, b: a.data.dtype == b.data.dtype,
}
exec(compile(ast.Module(body=definitions, type_ignores=[]), str(BOOTSTRAP), "exec"), production)
for name in ("become", "align_family", "match_updaters"):
    setattr(StorageMob, name, production[name])


class PartialSceneState(unittest.TestCase):
    def setUp(self):
        self.native = fixture()
        install_interactive_editing(self.native)
        self.child = StorageMob(x=1)
        self.group = StorageMob(self.child)
        self.scene = self.native.InteractiveScene(self.group)
        self.overlay = self.scene.selection_highlight = StorageMob(x=7)
        self.scene.add(self.overlay)

    def test_interactive_undo_redo_restores_original_family_and_owned_state(self):
        child = self.child
        payload = {"samples": np.array([1., 2.])}
        child.payload = self.group.payload = payload
        child.uniforms._extras["payload"] = payload
        self.group.named_child = child
        callback = lambda mob, dt: None
        child.updaters.append(callback)
        child.locked_data_keys.add("point")
        child.const_data_keys.add("rgba")
        child.locked_uniform_keys.add("opacity")
        self.scene.save_state()
        self.assertIsNone(self.scene.undo_stack[-1]._checkpoint)

        replacement = StorageMob(x=9)
        replacement.payload = ["new"]
        self.group.submobjects[:] = [replacement]
        self.group.named_child = replacement
        child.data["point"] += 10
        payload["samples"][:] = 20
        child.updaters.clear()
        child.locked_data_keys.clear()
        child.const_data_keys.clear()
        child.locked_uniform_keys.clear()
        self.overlay.data["point"] += 30
        overlay_records = self.overlay.data.copy()

        for _ in range(2):
            self.scene.undo()
            self.assertIs(self.group.submobjects[0], child)
            self.assertIs(self.group.named_child, child)
            self.assertEqual(storage[self.group], (child,))
            self.assertIn(self.group, child.parents)
            self.assertNotIn(self.group, replacement.parents)
            np.testing.assert_array_equal(child.get_points(), [[1., 0., 0.]])
            np.testing.assert_array_equal(child.payload["samples"], [1., 2.])
            self.assertIs(child.payload, self.group.payload)
            self.assertIs(child.payload, child.uniforms._extras["payload"])
            self.assertEqual(child.updaters, [callback])
            self.assertEqual(child.locked_data_keys, {"point"})
            self.assertEqual(child.const_data_keys, {"rgba"})
            self.assertEqual(child.locked_uniform_keys, {"opacity"})
            np.testing.assert_array_equal(self.overlay.data, overlay_records)
            self.assertEqual(self.scene.mobjects, [self.overlay, self.group])

            self.scene.redo()
            self.assertIs(self.group.submobjects[0], replacement)
            self.assertIs(self.group.named_child, replacement)
            self.assertEqual(storage[self.group], (replacement,))
            np.testing.assert_array_equal(replacement.get_points(), [[9., 0., 0.]])
            self.assertEqual(replacement.payload, ["new"])
            np.testing.assert_array_equal(self.overlay.data, overlay_records)

    def test_shared_descendants_survive_partial_restore(self):
        other = StorageMob(self.child)
        self.scene.add(other)
        saved = self.scene.get_state()
        self.group.submobjects[:] = [StorageMob(x=9)]
        other.submobjects[:] = [StorageMob(x=8)]
        self.child.data["point"] += 10
        self.scene.restore_state(saved)
        self.assertIs(self.group.submobjects[0], self.child)
        self.assertIs(other.submobjects[0], self.child)
        self.assertEqual(storage[self.group], (self.child,))
        self.assertEqual(storage[other], (self.child,))
        self.assertIn(self.group, self.child.parents)
        self.assertIn(other, self.child.parents)
        np.testing.assert_array_equal(self.child.get_points(), [[1., 0., 0.]])

    def test_reversing_parent_child_edges_has_no_transient_cycle(self):
        parent = self.group
        child = self.child
        saved = self.scene.get_state()
        parent.submobjects.clear()
        child.submobjects.append(parent)
        self.scene.clear()
        self.scene.add(child, self.overlay)
        self.scene.restore_state(saved)
        self.assertEqual(parent.submobjects, [child])
        self.assertEqual(child.submobjects, [])
        self.assertEqual(storage[parent], (child,))
        self.assertEqual(storage[child], ())
        self.assertIn(parent, child.parents)
        self.assertNotIn(child, parent.parents)
        self.assertEqual(self.scene.mobjects, [self.overlay, parent])

    def test_projection_refusal_precedes_topology_changes(self):
        self.child.payload = np.arange(20)
        self.scene.save_state()
        saved = self.scene.undo_stack[-1]
        replacement = StorageMob(x=9)
        self.group.submobjects[:] = [replacement]
        original_records = self.child.data.copy()
        with patch.object(scene_attributes, "_MAX_BYTES", 16):
            with self.assertRaisesRegex(ValueError, "budget"):
                self.scene.restore_state(saved)
        self.assertEqual(self.group.submobjects, [replacement])
        self.assertEqual(storage[self.group], (replacement,))
        self.assertIn(self.group, replacement.parents)
        self.assertNotIn(self.group, self.child.parents)
        np.testing.assert_array_equal(self.child.data, original_records)
        self.assertIs(self.scene.undo_stack[-1], saved)
        self.assertEqual(self.scene.redo_stack, [])

    def test_partial_restore_keeps_ignored_camera_data_and_pose_live(self):
        frame = self.scene.frame
        saved = self.native.SceneState(self.scene, ignore=[self.overlay, frame])
        self.assertIsNone(saved._checkpoint)
        self.group.submobjects[:] = [StorageMob(x=9)]
        frame.data["point"][:] = 4
        frame._core.set_center((3., 4., 5.))
        frame.label = ["live"]
        saved.restore_scene(self.scene)
        self.assertIs(self.group.submobjects[0], self.child)
        np.testing.assert_array_equal(frame.data["point"], np.full((5, 3), 4))
        self.assertEqual(frame._core.center(), (3., 4., 5.))
        self.assertEqual(frame.label, ["live"])
        self.assertEqual(self.scene.mobjects, [self.group])


if __name__ == "__main__":
    unittest.main()
