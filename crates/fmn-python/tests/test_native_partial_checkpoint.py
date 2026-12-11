"""Native partial SceneState acceptance; requires a built FrankenManim wheel."""
import unittest

import numpy as np

from test_parallel_batch_native import native_wheel_available


@unittest.skipUnless(native_wheel_available(), "requires the built FrankenManim native wheel")
class NativePartialCheckpoint(unittest.TestCase):
    def test_interactive_undo_redo_reconnects_retained_child_handles(self):
        import manimlib as m

        scene = m.InteractiveScene()
        child = m.Square()
        group = m.Group(child)
        group.named_child = child
        payload = {"samples": np.array([1., 2.])}
        child.payload = group.payload = payload
        child.uniforms._extras["checkpoint_payload"] = payload
        updater = lambda mob, dt: None
        child.add_updater(updater)
        child.locked_data_keys.add("point")
        child.const_data_keys.add("rgba")
        child.locked_uniform_keys.add("opacity")
        scene.selection_highlight = overlay = m.Group(m.Square())
        scene.add(group, overlay)
        expected = child.get_points().copy()
        scene.save_state()
        self.assertIsNone(scene.undo_stack[-1]._checkpoint)

        replacement = m.Square().shift(3 * m.RIGHT)
        group.submobjects[:] = [replacement]
        group.named_child = replacement
        replacement_points = replacement.get_points().copy()
        child.shift(m.UP)
        payload["samples"][:] = 8
        child.updaters.clear()
        child.locked_data_keys.clear()
        child.const_data_keys.clear()
        child.locked_uniform_keys.clear()
        overlay.shift(2 * m.UP)
        overlay_points = overlay.get_all_points().copy()

        for _ in range(2):
            scene.undo()
            self.assertIs(group.submobjects[0], child)
            self.assertIs(group.named_child, child)
            self.assertIn(group, child.parents)
            self.assertNotIn(group, replacement.parents)
            np.testing.assert_array_equal(child.get_points(), expected)
            np.testing.assert_array_equal(group.get_all_points(), expected)
            np.testing.assert_array_equal(child.payload["samples"], [1., 2.])
            self.assertIs(child.payload, group.payload)
            self.assertIs(child.payload, child.uniforms._extras["checkpoint_payload"])
            self.assertEqual(child.updaters, [updater])
            self.assertEqual(child.locked_data_keys, {"point"})
            self.assertEqual(child.const_data_keys, {"rgba"})
            self.assertEqual(child.locked_uniform_keys, {"opacity"})
            np.testing.assert_array_equal(overlay.get_all_points(), overlay_points)
            roots = scene.mobjects
            self.assertEqual({id(root) for root in roots}, {id(scene.frame), id(group), id(overlay)})
            self.assertEqual(roots.count(overlay), 1)

            scene.redo()
            self.assertIs(group.submobjects[0], replacement)
            self.assertIs(group.named_child, replacement)
            np.testing.assert_array_equal(group.get_all_points(), replacement_points)
            np.testing.assert_array_equal(overlay.get_all_points(), overlay_points)

    def test_partial_restore_reverses_ancestry_and_preserves_shared_handles(self):
        import manimlib as m

        scene = m.Scene()
        child = m.Square()
        parent = m.Group(child)
        other = m.Group(child)
        overlay = m.Group()
        scene.add(parent, other, overlay)
        expected = child.get_points().copy()
        saved = m.SceneState(scene, ignore=[overlay])
        parent.submobjects.clear()
        child.submobjects.append(parent)
        other.submobjects[:] = [m.Square().shift(m.RIGHT)]
        child.shift(m.UP)
        scene.remove(parent)
        scene.add(child)
        scene.restore_state(saved)
        self.assertEqual(scene.mobjects, [scene.frame, parent, other])
        self.assertIs(parent.submobjects[0], child)
        self.assertIs(other.submobjects[0], child)
        self.assertEqual(list(child.submobjects), [])
        self.assertIn(parent, child.parents)
        self.assertIn(other, child.parents)
        self.assertNotIn(child, parent.parents)
        np.testing.assert_array_equal(child.get_points(), expected)
        # The native root read above refreshes Python projections. Both saved
        # families must still expose the same child after that refresh.
        for root in (parent, other):
            self.assertIs(root.submobjects[0], child)


if __name__ == "__main__":
    unittest.main()
