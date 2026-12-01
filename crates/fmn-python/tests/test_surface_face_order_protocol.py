"""Exercise the shipped surface/updater methods against a capture of their Stage calls."""
import ast
from pathlib import Path
import sys
import unittest
from types import SimpleNamespace

import numpy as np

PYTHON = Path(__file__).resolve().parents[1] / "python"
sys.path.insert(0, str(PYTHON))
from fmn_python.surface_face_order import _face_order


class BridgeSurface:
    pass


def methods():
    parsed = ast.parse((PYTHON / "manimlib_bootstrap.py").read_text())
    names = {"Surface": ("sort_faces_back_to_front", "always_sort_to_camera", "compute_triangle_indices"),
             "Mobject": ("add_updater", "remove_updater", "clear_updaters")}
    nodes = [method for cls in parsed.body if isinstance(cls, ast.ClassDef) and cls.name in names
             for method in cls.body if getattr(method, 'name', '') in names[cls.name]]
    def publish(obj, encoded):
        obj.order = None if encoded is None else np.frombuffer(encoded, dtype="<u4").tolist()
    env = dict(_BridgeMobject=BridgeSurface, _np=np, _OUT=np.array([0., 0., 1.]), _surface_face_topology=lambda obj: obj.layout,
               _set_surface_face_order=publish)
    exec(compile(ast.Module(body=nodes, type_ignores=[]), "surface_methods", "exec"), env)
    return {name: env[name] for group in names.values() for name in group}


class Surface(BridgeSurface):
    locals().update(methods())

    def __init__(self, resolution=None):
        self.updaters = []
        self.order = None
        self.resolution = resolution
        count = 6 if resolution is None else int(np.prod(resolution))
        self.points = np.zeros((count, 3))
        self.data = np.zeros(count, dtype=[("surface_validity", "f4")])
        self.data["surface_validity"] = 1
        self.layout = (resolution, count)
        if resolution is None:
            self.triangle_indices = np.arange(count)
            self.points[:3, 2] = 1
            self.points[3:, 2] = -1
        else:
            self.compute_triangle_indices()

    def get_points(self): return self.points
    def get_center(self): return np.zeros(3)
    def get_sample_validity(self): return self.data["surface_validity"] == 1
    def _clear_native_updaters(self, recurse): pass
    def update(self, dt=0):
        for updater in list(self.updaters):
            updater(self)


class SurfaceFaceOrderTests(unittest.TestCase):
    def test_supplied_camera_suspension_and_freeze(self):
        surface = Surface()
        z = [10.]
        supplied = SimpleNamespace(get_location=lambda: np.array([0., 0., z[0]]))
        surface.always_sort_to_camera(supplied)
        self.assertEqual(surface.order, [1, 0])
        indices = surface.triangle_indices
        z[0] = -10.
        self.assertEqual(surface.order, [1, 0])  # Capture without an update cannot re-sort.
        surface.update()
        self.assertIs(surface.triangle_indices, indices)
        self.assertEqual(surface.order, [0, 1])
        surface.remove_updater(surface.updaters[-1])
        z[0] = 10.
        surface.update()
        self.assertEqual(surface.order, [0, 1])
        surface.always_sort_to_camera(supplied)
        surface.clear_updaters(recurse=False)
        z[0] = -10.
        surface.update()
        self.assertEqual(surface.order, [1, 0])

    def test_grid_order_respects_prior_permutations_and_holes(self):
        surface = Surface((3, 4))
        canonical = surface.triangle_indices.reshape(-1, 3).copy()
        surface.data["surface_validity"][6] = 0
        visible = surface.get_sample_validity()[canonical].all(axis=1)
        permutation = np.arange(len(canonical))[::-1]
        surface.points[:, 2] = np.arange(len(surface.points)) % 3
        for faces in (permutation, permutation[visible[permutation]]):
            surface.triangle_indices = canonical[faces].flatten()
            expected = faces[np.argsort(surface.points[canonical[faces, 0], 2])]
            surface.sort_faces_back_to_front()
            np.testing.assert_array_equal(surface.triangle_indices.reshape(-1, 3), canonical[expected])
            self.assertEqual(sorted(surface.order), list(range(len(canonical))))
            self.assertEqual([i for i in surface.order if visible[i]], expected[visible[expected]].tolist())

    def test_custom_topology_and_visible_subset_clear_old_order(self):
        surface = Surface((2, 3))
        original = surface.triangle_indices.reshape(-1, 3).copy()
        for table in (original[:1], np.tile(original[0], (4, 1)), np.array([[1, 0, 5]])):
            surface.triangle_indices = original[::-1].flatten()
            surface.sort_faces_back_to_front()
            self.assertIsNotNone(surface.order)
            surface.triangle_indices = table.flatten()
            surface.sort_faces_back_to_front()
            self.assertIsNone(surface.order)
            np.testing.assert_array_equal(surface.triangle_indices, table.flatten())

    def test_recompute_clears_sorted_grid_and_triangle_soup_orders(self):
        for shape in ((2, 3), None):
            with self.subTest(shape=shape):
                surface = Surface(shape)
                canonical = surface.triangle_indices.copy()
                surface.triangle_indices = canonical.reshape(-1, 3)[::-1].flatten()
                surface.sort_faces_back_to_front()
                self.assertIsNotNone(surface.order)
                np.testing.assert_array_equal(surface.compute_triangle_indices(), canonical)
                self.assertIsNone(surface.order)
        # Preparation uses the actual method unbound on ordinary metadata.
        for shape in ((0, 3), (2, 2)):
            holder = SimpleNamespace(resolution=shape)
            self.assertEqual(len(Surface.compute_triangle_indices(holder)), 0 if 0 in shape else 6)

    def test_negative_indices_and_read_only_input(self):
        surface = Surface()
        alternate = np.array([[-3, -2, -1], [0, 1, 2]], dtype=np.int8)
        np.testing.assert_array_equal(_face_order(surface, alternate, None, 6), [1, 0])
        surface.triangle_indices.flags.writeable = False
        with self.assertRaisesRegex(ValueError, "read-only"):
            surface.sort_faces_back_to_front()
        self.assertIsNone(surface.order)


if __name__ == "__main__":
    unittest.main()
