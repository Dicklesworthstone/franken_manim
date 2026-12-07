"""Production textured constructor dispatch with explicit native-storage doubles.

These tests prove Python MRO, schema retention and constructor failure ownership.
tests/textured_lifecycle.py supplies the real native resource/render acceptance.
"""
from pathlib import Path
import pathlib
import sys
from types import SimpleNamespace
import unittest

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))
from fmn_python.surface_textures import install_surface_textures


def environment():
    calls = []
    surface_dtype = [("point", np.float32, (3,)), ("d_normal_point", np.float32, (3,)),
                     ("rgba", np.float32, (4,))]
    texture_dtype = [("point", np.float32, (3,)), ("d_normal_point", np.float32, (3,)),
                     ("im_coords", np.float32, (2,)), ("opacity", np.float32, (1,))]

    def live(obj):
        obj.uniforms = {"shading": (.3, .2, .4), "depth_test": True, "is_fixed_in_frame": 0.}
        obj.submobjects, obj.updaters = [], []
        obj.locked_data_keys = set()
        obj.color, obj.opacity = "white", 1.

    class Mobject:
        data_dtype = surface_dtype
        z_index = 0
        def __init__(self, **seeds):
            if vars(self).get("initialized", False):
                raise RuntimeError("Mobject engine initialization may run only once")
            live(self)
            vars(self).update(seeds)
            self.data = np.zeros(0, dtype=self.data_dtype)
            self.initialized = True
            self.init_data()
            self.init_points()
            self.init_uniforms()
        def _is_bound(self):
            return vars(self).get("bound", False)
        def init_data(self):
            pass
        def init_points(self):
            pass
        def init_uniforms(self):
            pass
        def init_colors(self):
            self.set_color(self.color, self.opacity)
        def resize_points(self, count):
            if len(self.data) == count:
                return self
            result = np.zeros(count, dtype=self.data.dtype)
            keep = min(count, len(self.data))
            result[:keep] = self.data[:keep]
            self.data = result
            return self
        def n_records(self):
            return len(self.data)
        def set_shading(self, *value):
            self.uniforms["shading"] = tuple(value)
        def set_z_index(self, value):
            self.z_index = value
        def apply_depth_test(self):
            self.uniforms["depth_test"] = True
        def deactivate_depth_test(self):
            self.uniforms["depth_test"] = False
        def get_family(self):
            return [self, *self.submobjects]

    class Surface(Mobject):
        def __init__(self):
            self.resolution, self.u_range, self.v_range = (2, 3), (0, 1), (0, 1)
            self.epsilon, self.normal_nudge = .001, .001
            self.preferred_creation_axis, self.allow_undefined = 1, False
            Mobject.__init__(self, shading=(.3, .2, .4), depth_test=True)
            self.resize_points(6)
            self.data["point"] = np.arange(18).reshape(6, 3)
            self.data["d_normal_point"] = self.data["point"] + [0, 0, .001]
            self.data["rgba"][:, 3] = np.linspace(.2, .7, 6)
        def init_points(self):
            if isinstance(self, TexturedGeometry):
                raise TypeError("indexed geometry cannot regenerate a UV grid")
        def uv_func(self, u, v):
            return u, v, 0
        def init_uniforms(self):
            super().init_uniforms()
            self.set_shading(*self.shading)
            (self.apply_depth_test if self.depth_test else self.deactivate_depth_test)()
        def compute_triangle_indices(self):
            self.triangle_indices = np.arange(12)
            return self.triangle_indices

    class TexturedSurface(Surface):
        data_dtype = texture_dtype

    class TexturedGeometry(TexturedSurface):
        pass

    class Image:
        def set_opacity(self, value, recurse=True):
            self.data["opacity"][:] = value

    class Raster:
        def __init__(self, width, height, rgba):
            self.size, self.rgba = (width, height), rgba

    def shell():
        result = Surface.__new__(Surface)
        live(result)
        return result

    def surface_builder(target, source, payload, factory, dark=None):
        calls.append("surface")
        target.data = np.zeros(source.n_records(), dtype=texture_dtype)
        for key in ("point", "d_normal_point"):
            target.data[key] = source.data[key]
        target.data["opacity"][:, 0] = source.data["rgba"][:, 3]
        target.data["im_coords"] = [(0, 1), (0, .5), (0, 0), (1, 1), (1, .5), (1, 0)]
        target.uniforms = dict(source.uniforms)
        target.z_index = source.z_index
        target.resource = (payload, dark)
        target.topology = source.resolution
        return []

    def mesh_builder(target, vertices, faces, uv, payload, factory):
        calls.append("mesh")
        target.data = np.zeros(len(faces), dtype=texture_dtype)
        target.data["point"] = vertices[faces]
        target.data["d_normal_point"] = vertices[faces] + [0, 0, .001]
        target.data["im_coords"] = uv[faces] * [1, -1] + [0, 1]
        target.data["opacity"] = 1.
        target.resource, target.topology = (payload, None), "mesh"
        return []

    def initialize(target, source):
        if target._is_bound():
            raise RuntimeError("texture initialization requires a detached target")
        if len(target.data) != len(source.data):
            raise ValueError("authored textured records must match native topology")
        for name in ("point", "d_normal_point", "im_coords", "opacity"):
            if not np.isfinite(target.data[name]).all():
                raise ValueError("textured records must be finite")
        target.resource, target.topology = source.resource, source.topology

    native = SimpleNamespace(Mobject=Mobject, Surface=Surface,
        TexturedSurface=TexturedSurface, TexturedGeometry=TexturedGeometry, ImageMobject=Image,
        _np=np, _pathlib=pathlib, _RasterImage=Raster, _install_live_state=live,
        _build_textured_surface=surface_builder, _build_textured_geometry=mesh_builder,
        _initialize_textured_object=initialize, _native_surface_shell_factory=shell,
        _surface_grid_resolution=lambda owner: owner.topology if isinstance(owner.topology, tuple) else None,
        _family_preorder=lambda owner: owner.get_family(),
        _hang_native_children=lambda target, specs: None, _set_surface_face_order=lambda *args: None,
        _listify=lambda value: [value] if np.isscalar(value) else value, _CapabilityError=RuntimeError)
    install_surface_textures(native)
    return native, calls


class TexturedLifecycleTests(unittest.TestCase):
    def setUp(self):
        self.g, self.calls = environment()
        self.source = self.g.Surface()
        self.pixels = np.full((2, 2, 4), 255, dtype=np.uint8)
        self.mesh = SimpleNamespace(vertices=np.array([[0.,0.,0.], [1.,0.,0.], [0.,1.,0.]]),
            faces=np.array([[0,1,2]], dtype=np.uint32),
            visual=SimpleNamespace(uv=np.array([[0.,0.], [1.,0.], [0.,1.]])))

    def test_surface_and_geometry_run_cooperative_hooks_once(self):
        for base, source, expected in ((self.g.TexturedSurface, self.source, "surface"),
                                       (self.g.TexturedGeometry, self.mesh, "mesh")):
            events = []
            class Hooks:
                def init_data(self):
                    events.append("data")
                    self.metadata_seen = self.num_textures
                    super().init_data()
                def init_points(self):
                    events.append("points")
                    super().init_points()
                    self.data["point"][:, 0] += 2
                def init_uniforms(self):
                    events.append("uniforms")
                    super().init_uniforms()
                    self.set_shading(.8, .7, .6)
                def init_colors(self):
                    events.append("colors")
                    super().init_colors()
            class Authored(Hooks, base):
                pass
            obj = Authored(source, self.pixels, opacity=.4, shading=(.1, .2, .3), depth_test=False)
            self.assertEqual(events, ["data", "points", "uniforms", "colors"])
            self.assertEqual(obj.metadata_seen, 1)
            self.assertEqual(obj.uniforms["shading"], (.8, .7, .6))
            np.testing.assert_allclose(obj.data["opacity"], .4)
            self.assertEqual(self.calls[-1], expected)
            self.assertNotIn("_fmn_image_authoring_busy", vars(obj))

    def test_custom_fields_child_identity_and_views_survive(self):
        Base = self.g.TexturedSurface
        child = object()
        class Authored(Base):
            data_dtype = [*Base.data_dtype, ("mass", np.float32, (1,))]
            def init_data(self):
                super().init_data()
                self.resize_points(6)
                self.data["mass"] = 17
                self.original_view = self.data
                self.submobjects.append(child)
        obj = Authored(self.source, self.pixels)
        self.assertIn("mass", obj.data.dtype.names)
        self.assertIs(obj.original_view, obj.data)
        self.assertIs(obj.submobjects[0], child)
        np.testing.assert_array_equal(obj.data["mass"], 17)

    def test_source_alpha_ramp_and_current_native_style_are_preserved(self):
        self.source.uniforms.update(shading=(.9, .8, .7), depth_test=False, is_fixed_in_frame=.25)
        self.source.z_index = 8
        obj = self.g.TexturedSurface(self.source, self.pixels)
        np.testing.assert_allclose(obj.get_opacities(), np.linspace(.2, .7, 6))
        self.assertEqual(obj.uniforms["shading"], (.9, .8, .7))
        self.assertFalse(obj.uniforms["depth_test"])
        self.assertEqual(obj.uniforms["is_fixed_in_frame"], .25)
        self.assertEqual(obj.z_index, 8)

    def test_after_super_point_and_color_overrides_have_last_word(self):
        Base = self.g.TexturedSurface
        class Authored(Base):
            def init_points(self):
                super().init_points()
                self.data["im_coords"][:] = [.125, .875]
                self.data["opacity"][:] = .3
            def init_colors(self):
                super().init_colors()
                self.data["opacity"][0] = .9
        obj = Authored(self.source, self.pixels, opacity=.7)
        np.testing.assert_allclose(obj.data["im_coords"], np.tile([.125, .875], (6, 1)))
        np.testing.assert_allclose(obj.get_opacities(), [.9, .3, .3, .3, .3, .3])

    def test_uniform_hooks_override_explicit_flags_and_earlier_hooks_edit_seeds(self):
        Base = self.g.TexturedSurface
        calls = []
        class DrawOrder:
            def __int__(self):
                calls.append("int")
                return 5
        class Authored(Base):
            def init_data(self):
                super().init_data()
                self.seed_seen = (tuple(self.shading), self.depth_test, self.z_index)
                self.shading, self.depth_test = (.2, .4, .6), False
            def init_uniforms(self):
                super().init_uniforms()
                self.defaults_seen = (self.uniforms["shading"], self.uniforms["depth_test"],
                                      self.uniforms["is_fixed_in_frame"], self.z_index)
                self.set_shading(.8, .7, .6)
                self.apply_depth_test()
                self.uniforms["is_fixed_in_frame"] = .75
                self.set_z_index(12)
        obj = Authored(self.source, self.pixels, shading=(.1, .3, .5), depth_test=True,
                       is_fixed_in_frame=.25, z_index=DrawOrder())
        self.assertEqual(calls, ["int"])
        self.assertEqual(obj.seed_seen, ((.1, .3, .5), True, 5))
        self.assertEqual(obj.defaults_seen, ((.2, .4, .6), False, .25, 5))
        self.assertEqual(obj.uniforms["shading"], (.8, .7, .6))
        self.assertTrue(obj.uniforms["depth_test"])
        self.assertEqual(obj.uniforms["is_fixed_in_frame"], .75)
        self.assertEqual(obj.z_index, 12)

    def test_replacement_points_skip_super_and_remain_authoritative(self):
        for base, source, count in ((self.g.TexturedSurface, self.source, 6),
                                    (self.g.TexturedGeometry, self.mesh, 3)):
            class Authored(base):
                data_dtype = [*base.data_dtype, ("mass", np.float32, (1,))]
                def init_points(self):
                    self.resize_points(count)
                    self.data["point"][:] = [2, 3, 4]
                    self.data["d_normal_point"][:] = [2, 3, 5]
                    self.data["im_coords"][:] = [.25, .75]
                    self.data["opacity"][:] = .35
                    self.data["mass"][:] = 23
            obj = Authored(source, self.pixels, opacity=.9)
            np.testing.assert_array_equal(obj.data["point"], np.tile([2, 3, 4], (count, 1)))
            np.testing.assert_allclose(obj.get_opacities(), .35)
            np.testing.assert_array_equal(obj.data["mass"], 23)
            self.assertTrue(hasattr(obj, "resource"))

    def test_compute_triangle_indices_is_authored_once_after_hooks(self):
        Base = self.g.TexturedGeometry
        events = []
        class Authored(Base):
            def init_colors(self):
                events.append("colors")
            def compute_triangle_indices(self):
                events.append("indices")
                self.assertion = self.data["point"].copy()
                return super().compute_triangle_indices()
        obj = Authored(self.mesh, self.pixels)
        self.assertEqual(events, ["indices", "colors"])
        np.testing.assert_array_equal(obj.triangle_indices, np.arange(3))

    def test_inputs_are_frozen_before_authored_hooks(self):
        Base = self.g.TexturedGeometry
        mesh, pixels = self.mesh, self.pixels
        expected = mesh.vertices[mesh.faces.reshape(-1)].copy()
        original_pixels = pixels.tobytes()
        class Authored(Base):
            def init_data(self):
                super().init_data()
                mesh.vertices[:] = 99
                pixels[:] = 0
        obj = Authored(mesh, pixels)
        np.testing.assert_array_equal(obj.data["point"], expected)
        self.assertEqual(obj.resource[0].rgba, original_pixels)

    def test_distinct_nested_constructor_releases_each_context(self):
        Base = self.g.TexturedSurface
        source, pixels = self.source, self.pixels
        class Authored(Base):
            def init_data(self):
                self.nested = Base(source, pixels, opacity=.2)
                super().init_data()
        obj = Authored(source, pixels, opacity=.8)
        np.testing.assert_allclose(obj.get_opacities(), .8)
        np.testing.assert_allclose(obj.nested.get_opacities(), .2)
        self.assertEqual(self.calls, ["surface", "surface"])
        for item in (obj, obj.nested):
            self.assertNotIn("_fmn_image_authoring_busy", vars(item))

    def test_each_authored_hook_failure_preserves_original_exception_and_releases_context(self):
        for method in ("init_data", "init_points", "init_uniforms", "init_colors", "compute_triangle_indices"):
            with self.subTest(method=method):
                marker = LookupError(method)
                Base = self.g.TexturedSurface
                def fail(self):
                    raise marker
                Authored = type("Authored", (Base,), {method: fail})
                obj = Authored.__new__(Authored)
                with self.assertRaises(LookupError) as raised:
                    obj.__init__(self.source, self.pixels)
                self.assertIs(raised.exception, marker)
                self.assertNotIn("_fmn_image_authoring_busy", vars(obj))
                # If constructor state leaked, this would copy pending points
                # instead of invoking the current live regeneration method.
                events = []
                self.g.Surface.init_points = lambda owner: events.append(owner)
                Base.init_points(obj)
                self.assertEqual(events, [obj])

    def test_same_object_reentry_fails_and_next_distinct_constructor_succeeds(self):
        Base = self.g.TexturedSurface
        source, pixels = self.source, self.pixels
        class Authored(Base):
            def init_data(self):
                Base.__init__(self, source, pixels)
        obj = Authored.__new__(Authored)
        with self.assertRaisesRegex(RuntimeError, "reenter"):
            obj.__init__(source, pixels)
        self.assertNotIn("_fmn_image_authoring_busy", vars(obj))
        self.assertEqual(Base(source, pixels).n_records(), 6)

    def test_invalid_replacement_count_and_nonfinite_columns_are_refused(self):
        Base = self.g.TexturedSurface
        for bad in ("count", "point", "d_normal_point", "im_coords", "opacity"):
            with self.subTest(bad=bad):
                class Authored(Base):
                    def init_points(self):
                        super().init_points()
                        if bad == "count":
                            self.resize_points(3)
                        else:
                            self.data[bad][0] = np.nan
                obj = Authored.__new__(Authored)
                with self.assertRaises(ValueError):
                    obj.__init__(self.source, self.pixels)
                self.assertNotIn("_fmn_image_authoring_busy", vars(obj))

    def test_adoption_during_hook_is_refused_before_candidate_publication(self):
        Base = self.g.TexturedSurface
        class Authored(Base):
            def init_data(self):
                self.bound = True
        obj = Authored.__new__(Authored)
        with self.assertRaisesRegex(RuntimeError, "detached"):
            obj.__init__(self.source, self.pixels)
        self.assertFalse(hasattr(obj, "resource"))
        self.assertNotIn("_fmn_image_authoring_busy", vars(obj))

    def test_existing_bound_target_is_refused_before_input_conversion(self):
        Base = self.g.TexturedSurface
        obj = Base(self.source, self.pixels)
        obj.bound = True
        class Pixels:
            def __array__(self, *args, **kwargs):
                raise AssertionError("bound constructors must not convert their input")
        with self.assertRaisesRegex(RuntimeError, "detached"):
            obj.__init__(self.source, Pixels())
        self.assertEqual(self.calls, ["surface"])

    def test_live_points_delegates_to_later_surface_installer(self):
        obj = self.g.TexturedSurface(self.source, self.pixels)
        events = []
        self.g.Surface.init_points = lambda owner: events.append(owner)
        obj.init_points()
        self.assertEqual(events, [obj])
        self.assertEqual(self.calls, ["surface"])

    def test_live_mesh_points_keeps_the_existing_uv_grid_refusal(self):
        obj = self.g.TexturedGeometry(self.mesh, self.pixels)
        with self.assertRaisesRegex(TypeError, "indexed geometry"):
            obj.init_points()

    def test_surface_cannot_copy_itself(self):
        obj = self.g.TexturedSurface.__new__(self.g.TexturedSurface)
        with self.assertRaisesRegex(ValueError, "distinct"):
            obj.__init__(obj, self.pixels)
        self.assertEqual(self.calls, [])

    def test_explicit_nonzero_camera_lock_covers_constructor_decorations(self):
        Base, Mob = self.g.TexturedSurface, self.g.Mobject
        class Authored(Base):
            def init_data(self):
                self.decoration = Mob()
                self.decoration.uniforms["is_fixed_in_frame"] = .5
                self.submobjects.append(self.decoration)
        for fixed, expected in ((.25, .25), (0., .5)):
            obj = Authored(self.source, self.pixels, is_fixed_in_frame=fixed)
            self.assertEqual(obj.uniforms["is_fixed_in_frame"], fixed)
            self.assertEqual(obj.decoration.uniforms["is_fixed_in_frame"], expected)

    def test_colors_hook_can_observe_resource_topology_and_order_custom_points(self):
        Base = self.g.TexturedGeometry
        class Authored(Base):
            def init_points(self):
                self.resize_points(3)
                self.data["d_normal_point"][:] = [0, 0, 1]
                self.data["opacity"][:] = 1
            def init_colors(self):
                self.observed = (self.resource[0].size, self.topology, self.triangle_indices.copy())
                self.triangle_indices[:] = self.triangle_indices[::-1]
        obj = Authored(self.mesh, self.pixels)
        self.assertEqual(obj.observed[:2], ((2, 2), "mesh"))
        np.testing.assert_array_equal(obj.observed[2], [0, 1, 2])
        np.testing.assert_array_equal(obj.triangle_indices, [2, 1, 0])

    def test_source_uv_function_is_available_before_authored_hooks(self):
        self.source.uv_func = lambda u, v: (u, v, u * v + 2)
        Base = self.g.TexturedSurface
        class Authored(Base):
            def init_data(self):
                super().init_data()
                self.sample = self.uv_func(.5, .25)
        obj = Authored(self.source, self.pixels)
        self.assertIs(obj.uv_func, self.source.uv_func)
        self.assertEqual(obj.sample, (.5, .25, 2.125))

    def test_hook_cannot_change_python_resolution_away_from_prepared_native_topology(self):
        Base = self.g.TexturedSurface
        for method in ("init_data", "init_points", "init_colors"):
            with self.subTest(method=method):
                def change(self):
                    getattr(super(Authored, self), method)()
                    self.resolution = (3, 2)  # Same six rows, different faces.
                Authored = type("ChangedGrid", (Base,), {method: change})
                with self.assertRaisesRegex(ValueError, "native topology"):
                    Authored(self.source, self.pixels)


if __name__ == "__main__":
    unittest.main()
