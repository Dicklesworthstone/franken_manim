"""Authored textured subclasses on real Atlas records and retained Lumen output.

The Rust portal_texture_init test executes this fixture against the installed
native module. Protocol doubles do not satisfy these acceptance assertions.
"""
import copy
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest

import numpy as np
import manimlib as m


PIXELS = np.array([[[240, 20, 10, 255], [10, 230, 50, 127]],
                   [[5, 30, 245, 255], [250, 220, 5, 191]]], dtype=np.uint8)


def raster(pixels=PIXELS):
    height, width = pixels.shape[:2]
    return m._RasterImage(width, height, pixels.tobytes())


def surface(**kwargs):
    return m.Surface(u_range=(-2, 2), v_range=(-1.5, 1.5), resolution=(3, 4), **kwargs)


def mesh():
    return SimpleNamespace(
        vertices=np.array([[-2., -1.5, 0.], [2., -1.5, 0.], [2., 1.5, 0.], [-2., 1.5, 0.]]),
        faces=np.array([[3, 0, 2], [2, 0, 1]], dtype=np.uint32),
        visual=SimpleNamespace(uv=np.array([[0., 0.], [1., 0.], [1., 1.], [0., 1.]])),
    )


def direct(source, pixels=PIXELS):
    """Independent native builders; no constructor or admission under test."""
    obj = m._native_surface_shell_factory()
    if isinstance(source, m.Surface):
        children = m._build_textured_surface(obj, source, raster(pixels), m._native_surface_shell_factory)
    else:
        children = m._build_textured_geometry(obj, source.vertices, source.faces.reshape(-1),
                                             source.visual.uv, raster(pixels), m._native_surface_shell_factory)
    if children:
        raise AssertionError("native textured leaf unexpectedly has children")
    return obj


def capture(obj):
    return m.Camera(resolution=(96, 64)).capture_snapshot(obj).png()


class TexturedLifecycleTests(unittest.TestCase):
    def test_real_mro_hooks_and_recipe_metadata_for_both_texture_kinds(self):
        for base, source in ((m.TexturedSurface, surface()), (m.TexturedGeometry, mesh())):
            with self.subTest(base=base.__name__):
                class Hooks:
                    def init_data(self):
                        self.events = ['data']
                        self.seeds = (self.opacity, tuple(self.shading), self.depth_test, self.num_textures)
                        super().init_data()
                    def init_points(self):
                        self.events.append('points')
                        super().init_points()
                        np.testing.assert_array_equal(self.get_pixel_array(), PIXELS)
                        self.data['point'][:, 0] += .25
                    def init_uniforms(self):
                        self.events.append('uniforms')
                        super().init_uniforms()
                    def init_colors(self):
                        self.events.append('colors')
                        super().init_colors()
                    def compute_triangle_indices(self):
                        self.events.append('indices')
                        return super().compute_triangle_indices()
                class Authored(Hooks, base):
                    pass
                obj = Authored(source, PIXELS, opacity=.4, shading=(.1, .2, .3), depth_test=False)
                self.assertEqual(obj.events, ['data', 'points', 'uniforms', 'indices', 'colors'])
                self.assertEqual(obj.seeds, (.4, (.1, .2, .3), False, 1))
                expected = direct(source)
                expected.data['point'][:, 0] += .25
                np.testing.assert_array_equal(obj.get_points(), expected.get_points())
                np.testing.assert_allclose(obj.get_opacities(), .4)
                self.assertNotIn('_fmn_image_authoring_busy', vars(obj))
                self.assertFalse(any(isinstance(value, m._RasterImage) for value in vars(obj).values()))

    def test_custom_fields_children_and_same_schema_views_survive(self):
        for base, source, count in ((m.TexturedSurface, surface(), 12), (m.TexturedGeometry, mesh(), 6)):
            with self.subTest(base=base.__name__):
                class Authored(base):
                    data_dtype = base.data_dtype + [('mass', 1)]
                    def init_data(self):
                        super().init_data()
                        self.resize_points(count)
                        self.data['mass'][:] = 17
                        self.early_view = self.data
                        self.decoration = m.Dot(radius=.05).shift(m.RIGHT)
                        self.add(self.decoration)
                    def init_points(self):
                        super().init_points()
                        self.point_view = self.data
                        self.rotate(.2, axis=m.UP)
                obj = Authored(source, PIXELS)
                self.assertEqual(obj.submobjects, [obj.decoration])
                self.assertEqual(obj.decoration.parents, [obj])
                self.assertIn('mass', obj.data.dtype.names)
                obj.early_view['mass'][:] = 9
                np.testing.assert_array_equal(obj.data['mass'], 9)
                obj.point_view['opacity'][:] = .25
                np.testing.assert_allclose(obj.get_opacities(), .25)
                for clone in (obj.copy(), copy.deepcopy(obj)):
                    self.assertEqual(clone.data.dtype, obj.data.dtype)
                    np.testing.assert_array_equal(clone.data, obj.data)
                    self.assertIs(clone.decoration, clone.submobjects[0])
                    self.assertIsNot(clone.decoration, obj.decoration)
                    self.assertEqual(capture(clone), capture(obj))
                scene = m.Scene()
                scene.add(obj)
                obj.point_view['opacity'][:] = .6
                np.testing.assert_allclose(obj.get_opacities(), .6)
                self.assertEqual(obj.decoration.parents, [obj])

    def test_source_alpha_ramp_and_current_material_are_preserved(self):
        source = surface()
        alpha = np.linspace(.2, .8, source.n_records()).astype(np.float32)
        source.data['rgba'][:, 3] = alpha
        source.set_shading(.8, .6, .4).deactivate_depth_test().set_z_index(7)
        source.uniforms['is_fixed_in_frame'] = .25
        class Authored(m.TexturedSurface):
            def init_data(self):
                self.seeds = tuple(self.shading), self.depth_test, self.z_index
                super().init_data()
            def init_colors(self):
                super().init_colors()
        obj = Authored(source, PIXELS)
        self.assertEqual(obj.seeds, ((.8, .6, .4), False, 7))
        np.testing.assert_array_equal(obj.get_opacities(), alpha)
        self.assertEqual(obj.uniforms['is_fixed_in_frame'], .25)
        self.assertEqual(capture(obj), capture(direct(source)))

    def test_authored_uniforms_override_explicit_constructor_options(self):
        calls = []
        class DrawOrder:
            def __int__(self):
                calls.append('int')
                return 5
        class Authored(m.TexturedSurface):
            def init_uniforms(self):
                super().init_uniforms()
                self.seen = (tuple(self.uniforms['shading']), self.uniforms['depth_test'],
                             self.uniforms['is_fixed_in_frame'], self.z_index)
                self.set_shading(.8, .7, .6)
                self.apply_depth_test()
                self.uniforms['is_fixed_in_frame'] = .75
                self.set_z_index(12)
        obj = Authored(surface(), PIXELS, shading=(.1, .2, .3), depth_test=False,
                       is_fixed_in_frame=.25, z_index=DrawOrder())
        self.assertEqual(calls, ['int'])
        self.assertEqual(obj.seen, ((.1, .2, .3), False, .25, 5))
        self.assertEqual(tuple(obj.uniforms['shading']), (.8, .7, .6))
        self.assertTrue(obj.uniforms['depth_test'])
        self.assertEqual(obj.uniforms['is_fixed_in_frame'], .75)
        self.assertEqual(obj.z_index, 12)
        before = obj._engine_state()['snapshot']
        obj.set_z_index(12)
        self.assertEqual(obj._engine_state()['snapshot'], before)

    def test_replacement_points_without_super_gain_real_native_texture_topology(self):
        for base, source in ((m.TexturedSurface, surface()), (m.TexturedGeometry, mesh())):
            with self.subTest(base=base.__name__):
                expected = direct(source)
                records = expected.data.copy()
                records['im_coords'][:, 0] = 1 - records['im_coords'][:, 0]
                records['opacity'][:] = .35
                class Authored(base):
                    data_dtype = base.data_dtype + [('mass', 1)]
                    def init_points(self):
                        self.resize_points(len(records))
                        for key in records.dtype.names:
                            self.data[key][:] = records[key]
                        self.data['mass'][:] = 23
                        self.live_view = self.data
                    def init_uniforms(self):
                        super().init_uniforms()
                        self.set_shading(0, 0, 0)
                obj = Authored(source, PIXELS, opacity=.9)
                for key in records.dtype.names:
                    np.testing.assert_array_equal(obj.data[key], records[key])
                expected.data['im_coords'][:] = records['im_coords']
                expected.data['opacity'][:] = .35
                expected.set_shading(0, 0, 0)
                self.assertEqual(capture(obj), capture(expected))
                obj.live_view['mass'][:] = 41
                np.testing.assert_array_equal(obj.data['mass'], 41)

    def test_authored_uv_pose_and_alpha_hooks_control_native_pixels(self):
        class Authored(m.TexturedSurface):
            def init_points(self):
                super().init_points()
                self.data['im_coords'][:, 0] = 1 - self.data['im_coords'][:, 0]
                self.rotate(.3, axis=m.UP).shift(.25 * m.RIGHT)
            def init_colors(self):
                self.set_opacity(.4)
        source = surface(shading=(0, 0, 0))
        actual = Authored(source, PIXELS)
        expected = direct(source)
        expected.data['im_coords'][:, 0] = 1 - expected.data['im_coords'][:, 0]
        expected.data['opacity'][:] = .4
        expected.rotate(.3, axis=m.UP).shift(.25 * m.RIGHT)
        self.assertEqual(capture(actual), capture(expected))
        self.assertNotEqual(capture(actual), capture(direct(source)))

    def test_mask_promotion_preserves_custom_fields_and_view_generations(self):
        source = m.ParametricSurface(lambda u, v: (u, v, float('nan') if u == v == 0 else 0),
            u_range=(-1, 1), v_range=(-1, 1), resolution=(3, 3), allow_undefined=True)
        class Authored(m.TexturedSurface):
            data_dtype = m.TexturedSurface.data_dtype + [('mass', 1)]
            def init_data(self):
                super().init_data()
                self.resize_points(9)
                self.data['mass'][:] = 17
                self.old_schema = self.data
            def init_points(self):
                super().init_points()
                self.old_after_promotion = self.old_schema.copy()
                self.current_view = self.data
                self.data['surface_validity'][0] = 0
        obj = Authored(source, PIXELS)
        self.assertNotIn('surface_validity', obj.old_schema.dtype.names)
        self.assertIn('mass', obj.data.dtype.names)
        self.assertIn('surface_validity', obj.data.dtype.names)
        self.assertFalse(obj.get_sample_validity()[0])
        self.assertFalse(obj.get_sample_validity()[4])
        np.testing.assert_array_equal(obj.old_schema, obj.old_after_promotion)
        obj.old_schema['mass'][:] = 5
        np.testing.assert_array_equal(obj.data['mass'], 17)
        obj.current_view['mass'][:] = 29
        np.testing.assert_array_equal(obj.data['mass'], 29)
        expected = direct(source)
        expected.data['surface_validity'][0] = 0
        self.assertEqual(capture(obj), capture(expected))

    def test_constructor_decorations_share_explicit_camera_attachment(self):
        class Authored(m.TexturedSurface):
            def init_data(self):
                super().init_data()
                self.decoration = m.Dot(radius=.1).shift(2 * m.RIGHT)
                self.decoration.uniforms['is_fixed_in_frame'] = .5
                self.add(self.decoration)
        for fixed, child_fixed in ((.25, .25), (0., .5)):
            obj = Authored(surface(), PIXELS, is_fixed_in_frame=fixed)
            self.assertEqual(obj.uniforms['is_fixed_in_frame'], fixed)
            self.assertEqual(obj.decoration.uniforms['is_fixed_in_frame'], child_fixed)
            self.assertEqual(obj.decoration.parents, [obj])

    def test_mesh_input_and_material_are_frozen_before_authored_callbacks(self):
        geometry, pixels = mesh(), PIXELS.copy()
        expected = direct(geometry, pixels)
        class Authored(m.TexturedGeometry):
            def init_data(self):
                super().init_data()
                geometry.vertices[:] = 99
                pixels[:] = 0
        obj = Authored(geometry, pixels)
        np.testing.assert_array_equal(obj.get_points(), expected.get_points())
        np.testing.assert_array_equal(obj.get_pixel_array(), PIXELS)
        self.assertEqual(capture(obj), capture(expected))

    def test_hook_failures_and_reentrancy_release_constructor_ownership(self):
        source = surface()
        for method in ('init_data', 'init_points', 'init_uniforms', 'init_colors', 'compute_triangle_indices'):
            with self.subTest(method=method):
                marker = LookupError(method)
                def fail(self):
                    raise marker
                Authored = type('AuthoredTexture', (m.TexturedSurface,), {method: fail})
                obj = Authored.__new__(Authored)
                with self.assertRaises(LookupError) as raised:
                    obj.__init__(source, PIXELS)
                self.assertIs(raised.exception, marker)
                self.assertNotIn('_fmn_image_authoring_busy', vars(obj))
        class Reentrant(m.TexturedSurface):
            def init_data(self):
                m.TexturedSurface.__init__(self, source, PIXELS)
        with self.assertRaisesRegex(RuntimeError, 'reenter'):
            Reentrant(source, PIXELS)
        class Nested(m.TexturedSurface):
            def init_data(self):
                self.nested = m.TexturedSurface(source, PIXELS)
                super().init_data()
        self.assertEqual(Nested(source, PIXELS).nested._image_dimensions(), (2, 2))

    def test_invalid_authored_records_and_adoption_are_refused(self):
        source = surface()
        for bad in ('count', 'point', 'd_normal_point', 'im_coords', 'opacity'):
            with self.subTest(bad=bad):
                class Invalid(m.TexturedSurface):
                    def init_points(self):
                        super().init_points()
                        if bad == 'count':
                            self.resize_points(3)
                        else:
                            self.data[bad][0] = np.nan
                with self.assertRaises(ValueError):
                    Invalid(source, PIXELS)
        class WrongSchema(m.TexturedSurface):
            data_dtype = m.TexturedSurface.data_dtype[:-1] + [('opacity', 2)]
        with self.assertRaisesRegex(ValueError, 'opacity scalar'):
            WrongSchema(source, PIXELS)
        scene = m.Scene()
        class Adopted(m.TexturedSurface):
            def init_data(self):
                super().init_data()
                scene.add(self)
        obj = Adopted.__new__(Adopted)
        with self.assertRaisesRegex(RuntimeError, 'detached'):
            obj.__init__(source, PIXELS)
        self.assertNotIn('_fmn_image_authoring_busy', vars(obj))
        self.assertEqual(scene.mobjects, [obj])
        self.assertEqual(obj.n_records(), 0)

    def test_live_regeneration_still_uses_current_source_and_retains_material(self):
        source = surface()
        obj = m.TexturedSurface(source, PIXELS)
        source.shift(.5 * m.OUT)
        obj.init_points()
        np.testing.assert_array_equal(obj.get_points(), source.get_points())
        np.testing.assert_array_equal(obj.get_pixel_array(), PIXELS)
        source.set_resolution((4, 5))
        obj.set_resolution((4, 5))
        self.assertEqual(obj.n_records(), 20)
        self.assertEqual(obj.resolution, (4, 5))
        np.testing.assert_array_equal(obj.get_pixel_array(), PIXELS)
        with self.assertRaises(TypeError):
            m.TexturedGeometry(mesh(), PIXELS).init_points()

    def test_rendered_animation_is_identical_across_native_thread_counts(self):
        class Authored(m.TexturedSurface):
            data_dtype = m.TexturedSurface.data_dtype + [('mass', 1)]
            def init_points(self):
                super().init_points()
                self.data['mass'][:] = 5
                self.data['im_coords'][:, 0] = 1 - self.data['im_coords'][:, 0]
        class Example(m.Scene):
            default_camera_config = dict(resolution=(64, 40), fps=8)
            def construct(self):
                obj = Authored(surface(), PIXELS, shading=(0, 0, 0))
                self.add(obj)
                self.play(m.Rotate(obj, .5, axis=m.UP), run_time=.25, rate_func=m.linear)
        sequences = []
        with tempfile.TemporaryDirectory(prefix='fmn-texture-hooks-') as directory:
            for threads in (1, 4):
                result = Example().render(Path(directory) / str(threads), format='png_sequence', threads=threads)
                frames = [path.read_bytes() for path in sorted(result.destination.glob('*.png'))]
                self.assertEqual(result.frame_count, 2)
                self.assertEqual(len(frames), 2)
                self.assertNotEqual(frames[0], frames[1])
                sequences.append(frames)
        self.assertEqual(sequences[0], sequences[1])

    def test_colors_hook_sees_custom_topology_and_keeps_its_face_order(self):
        geometry = mesh()
        expected = direct(geometry)
        records = expected.data.copy()
        class Authored(m.TexturedGeometry):
            def init_points(self):
                self.resize_points(len(records))
                for key in records.dtype.names:
                    self.data[key][:] = records[key]
            def init_colors(self):
                np.testing.assert_array_equal(self.get_pixel_array(), PIXELS)
                self.observed_indices = self.get_triangle_indices().copy()
                self.sort_faces_back_to_front(-m.RIGHT)
                self.authored_indices = self.get_triangle_indices().copy()
        obj = Authored(geometry, PIXELS)
        np.testing.assert_array_equal(obj.observed_indices, np.arange(6))
        np.testing.assert_array_equal(obj.get_triangle_indices(), obj.authored_indices)
        self.assertFalse(np.array_equal(obj.authored_indices, obj.observed_indices))
        # This is the native retained order, not just a Python mirror.
        self.assertEqual(m._surface_face_topology(obj), (None, 6))
        before = obj._engine_state()['snapshot']
        obj.sort_faces_back_to_front(-m.RIGHT)
        self.assertEqual(obj._engine_state()['snapshot'], before)

    def test_source_uv_callable_is_visible_to_authored_initialization(self):
        source = m.ParametricSurface(lambda u, v: (u, v, .2 * u * v), resolution=(3, 4))
        class Authored(m.TexturedSurface):
            def init_data(self):
                self.sample = self.uv_func(.5, .25)
                super().init_data()
        obj = Authored(source, PIXELS)
        np.testing.assert_array_equal(obj.sample, source.uv_func(.5, .25))

    def test_hook_resolution_changes_cannot_mismatch_native_faces(self):
        for method in ('init_data', 'init_points', 'init_colors'):
            with self.subTest(method=method):
                def change(self):
                    getattr(super(Authored, self), method)()
                    self.resolution = (4, 3)  # Same twelve rows, different UV cells.
                Authored = type('ChangedGrid', (m.TexturedSurface,), {method: change})
                with self.assertRaisesRegex(ValueError, 'native topology'):
                    Authored(surface(), PIXELS)


def run_textured_lifecycle():
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(TexturedLifecycleTests)
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    if not result.wasSuccessful():
        raise AssertionError('native textured subclass lifecycle acceptance failed')
    return result.testsRun


if __name__ == '__main__':
    run_textured_lifecycle()
