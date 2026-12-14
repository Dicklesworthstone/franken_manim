"""Real raster animations through Choreo, native materials and frame publication."""
from __future__ import annotations

import copy
from pathlib import Path
from types import SimpleNamespace
import tempfile
import unittest

import numpy as np
import manimlib as m
from fmn_python.raster_animation import GifPlayback, RasterTransition


def pixels(color, shape=(2, 3)):
    return np.full((*shape, 4), color, dtype=np.uint8)


RED = (255, 0, 0, 255)
GREEN = (0, 255, 0, 255)
BLUE = (0, 0, 255, 255)
PURPLE = (188, 0, 188, 255)
CYAN = (0, 188, 188, 255)

# Three 3x2 Pillow-indexed frames, delays 2/4/2 centiseconds, one repeat.
GIF = bytes.fromhex(
    "47494638396103000200810000ff000000000000000000000021ff0b4e45545343415045322e30"
    "030101000021f90404020000002c00000000030002000008060001081c18100021f90405040001"
    "002c00000000030002008100ff0000000000000000000008060001081c18100021f904050200"
    "01002c0000000003000200810000ff00000000000000000008060001081c1810003b")


class GifPlaybackTests(unittest.TestCase):
    def test_timed_boundaries_backwards_seek_and_final_frame(self):
        clip = GifPlayback(GIF, height=2)
        self.assertEqual((clip.frame_delays, clip.repeat_count, clip.cycles), ((2,4,2), 1, 2))
        self.assertAlmostEqual(clip.run_time, .16)
        self.assertTrue(m._requires_python_animation(clip))
        image = clip.mobject
        clip.begin()
        for alpha, color in [(0, RED), (.125, GREEN), (.375, BLUE), (.5, RED),
                             (.875, BLUE), (.625, GREEN), (0, RED)]:
            clip.interpolate(alpha)
            np.testing.assert_array_equal(image.get_pixel_array(), pixels(color))
        clip.finish()
        np.testing.assert_array_equal(image.get_pixel_array(), pixels(BLUE))

    def test_freezes_source_and_preserves_an_existing_image_quad(self):
        image = m.ImageMobject(pixels(GREEN)).rotate(.3).shift(m.RIGHT)
        points = image.get_points().copy()
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "sequence.gif"
            path.write_bytes(GIF)
            clip = GifPlayback(path, image=image, cycles=1, run_time=.25)
            path.unlink()
        self.assertIs(clip.mobject, image)
        scene = m.Scene()
        scene.add(image)
        scene.play(clip)
        np.testing.assert_array_equal(image.get_pixel_array(), pixels(BLUE))
        np.testing.assert_array_equal(image.get_points(), points)
        self.assertEqual(image.image_path, str(path))

    def test_zero_delay_and_fractional_frame_boundary(self):
        clip = GifPlayback(GIF.replace(b"\x04\x02\x00\x00\x00\x2c",
                                      b"\x04\x3a\x00\x00\x00\x2c", 1)
                           .replace(b"\x05\x04\x00\x01\x00\x2c",
                                    b"\x05\x00\x00\x01\x00\x2c", 1)
                           .replace(b"\x05\x02\x00\x01\x00\x2c",
                                    b"\x05\x29\x00\x01\x00\x2c", 1), cycles=1)
        self.assertEqual(clip.frame_delays, (58, 0, 41))
        self.assertEqual(clip.run_time, 1)
        clip.begin()
        for alpha, color in ((np.nextafter(.58, 0), RED), (.58, GREEN), (.59, BLUE)):
            clip.interpolate(alpha)
            np.testing.assert_array_equal(clip.mobject.get_pixel_array(), pixels(color))
        clip.finish()

    def test_encoded_centiseconds_do_not_add_a_rounded_up_capture(self):
        class OriginalDuration(m.Scene):
            def construct(self):
                self.play(GifPlayback(GIF))
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "sequence"
            receipt = OriginalDuration().render(output, format="png_sequence", fps=100,
                                                resolution=(24,16), threads=1)
            self.assertEqual(receipt.frame_count, 16)
            self.assertEqual(len(list(output.glob("*.png"))), 16)

    def test_scene_records_distinct_frames(self):
        class MovingPicture(m.Scene):
            def construct(self):
                self.play(GifPlayback(GIF, height=4, cycles=1, run_time=1))
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "sequence"
            receipt = MovingPicture().render(output, format="png_sequence", fps=8,
                                             resolution=(48,32), threads=1)
            frames = [p.read_bytes() for p in sorted(output.glob("*.png"))]
            self.assertEqual((receipt.frame_count, len(frames)), (8,8))
            self.assertEqual(len(set(frames)), 3)

    def test_infinite_loop_metadata_selects_one_finite_cycle_by_default(self):
        source = GIF.replace(b"\x03\x01\x01\x00\x00", b"\x03\x01\x00\x00\x00", 1)
        self.assertAlmostEqual(GifPlayback(source).run_time, .08)
        self.assertAlmostEqual(GifPlayback(source, cycles=3).run_time, .24)
        image = m.ImageMobject(pixels(GREEN))
        with self.assertRaises(ValueError):
            GifPlayback(GIF[:-1], image=image)
        np.testing.assert_array_equal(image.get_pixel_array(), pixels(GREEN))
        for count in (0, 65537):
            with self.assertRaises(ValueError): GifPlayback(GIF, cycles=count)


def mesh():
    return SimpleNamespace(vertices=np.array([[-1,-1,0],[1,-1,0],[1,1,0],[-1,1,0]]),
                           faces=np.array([[0,1,2],[0,2,3]]),
                           visual=SimpleNamespace(uv=np.array([[0,0],[1,0],[1,1],[0,1]])))


def capture(obj):
    return m.Camera(resolution=(48, 32), background_opacity=0).capture_snapshot(obj)


class RasterAnimationTests(unittest.TestCase):
    def setUp(self):
        self.obj = m.ImageMobject(pixels(RED), height=2)

    def animation(self, obj=None, end=BLUE, **kwargs):
        return RasterTransition(self.obj if obj is None else obj, pixels(end),
                                rate_func=m.linear, **kwargs)

    def test_public_type_and_builder_preserve_native_class_and_alias_identity(self):
        from manimlib.mobject.types.image_mobject import ImageMobject
        self.assertIs(ImageMobject, m.ImageMobject)
        self.assertTrue(issubclass(RasterTransition, m.Animation))
        self.assertIs(type(self.obj.animate.set_image(pixels(BLUE)).build()), RasterTransition)
        self.assertIs(type(self.obj.animate.set_pixel_array(pixels(BLUE)).build()), RasterTransition)

    def test_material_setters_chain_with_geometry_and_opacity_in_both_orders(self):
        for setter in ('set_image', 'set_pixel_array'):
            for material_first in (True, False):
                with self.subTest(setter=setter, material_first=material_first):
                    obj = m.ImageMobject(pixels(RED), height=2).shift(m.LEFT)
                    original = obj.data.copy()
                    builder = obj.animate(rate_func='linear' if material_first else m.linear)
                    if material_first:
                        getattr(builder, setter)(pixels(BLUE)).shift(2 * m.RIGHT).set_opacity(.5)
                    else:
                        getattr(builder.shift(2 * m.RIGHT).set_opacity(.5), setter)(pixels(BLUE))
                    np.testing.assert_array_equal(obj.data, original)
                    np.testing.assert_array_equal(obj.get_pixel_array(), pixels(RED))
                    animation = builder.build()
                    self.assertIsInstance(animation, m.Transform)
                    self.assertTrue(animation.suspend_mobject_updating)
                    self.assertTrue(m._requires_python_animation(animation))
                    animation.begin()
                    animation.interpolate(.5)
                    expected = m.ImageMobject(pixels(PURPLE), height=2).set_opacity(.75)
                    np.testing.assert_array_equal(obj.get_pixel_array(), pixels(PURPLE))
                    np.testing.assert_allclose(obj.get_points(), expected.get_points(), atol=1e-7)
                    self.assertEqual(capture(obj).png(), capture(expected).png())
                    animation.finish()
                    np.testing.assert_array_equal(obj.get_pixel_array(), pixels(BLUE))
                    np.testing.assert_allclose(obj.get_center(), m.RIGHT, atol=1e-7)
                    np.testing.assert_allclose(obj.data['opacity'], .5, atol=1e-7)
                    self.assertFalse(obj._is_updating_suspended())

        # Later setters replace the authored endpoint, without becoming a
        # second animation or reverting the placement already on the target.
        obj = m.ImageMobject(pixels(RED), height=2)
        animation = obj.animate(rate_func=m.linear).set_pixel_array(pixels(GREEN)).shift(m.RIGHT)
        animation = animation.set_image(pixels(BLUE)).set_opacity(.5).build()
        animation.begin()
        animation.interpolate(.5)
        expected = m.ImageMobject(pixels(PURPLE), height=2).shift(.5 * m.RIGHT).set_opacity(.75)
        self.assertEqual(capture(obj).png(), capture(expected).png())
        animation.finish()
        np.testing.assert_array_equal(obj.get_pixel_array(), pixels(BLUE))
        np.testing.assert_allclose(obj.get_center(), m.RIGHT, atol=1e-7)

    def test_chaining_freezes_input_once_and_captures_current_start_at_begin(self):
        for material_first in (True, False):
            obj = m.ImageMobject(pixels(RED), height=2).shift(m.LEFT)
            data, conversions = pixels(BLUE), []

            class Input:
                def __array__(self, *args, **kwargs):
                    conversions.append('array')
                    return data

            builder = obj.animate(rate_func=m.linear)
            if material_first:
                builder.set_pixel_array(Input()).shift(2 * m.RIGHT)
            else:
                builder.shift(2 * m.RIGHT).set_pixel_array(Input())
            data[:] = RED
            obj.set_pixel_array(pixels(GREEN)).shift(m.UP)
            animation = builder.build()
            animation.begin()
            animation.interpolate(.5)
            expected = m.ImageMobject(pixels(CYAN), height=2).shift(.5 * m.UP)
            self.assertEqual(conversions, ['array'])
            self.assertEqual(capture(obj).png(), capture(expected).png())
            animation.finish()
            np.testing.assert_array_equal(obj.get_pixel_array(), pixels(BLUE))
            np.testing.assert_allclose(obj.get_center(), m.RIGHT, atol=1e-7)

    def test_chained_path_easing_time_span_and_final_alpha_share_transform_clock(self):
        obj = m.ImageMobject(pixels(RED), height=2).shift(m.LEFT)
        seen = []

        def rate(alpha):
            seen.append(alpha)
            return alpha

        animation = obj.animate(
            run_time=2, time_span=(.5, 1.5), path_arc=m.PI,
            rate_func=rate, final_alpha_value=.5,
            suspend_mobject_updating=False,
        ).set_pixel_array(pixels(BLUE)).shift(2 * m.RIGHT).build()
        self.assertFalse(animation.suspend_mobject_updating)
        animation.begin()
        animation.interpolate(.25)
        np.testing.assert_array_equal(obj.get_pixel_array(), pixels(RED))
        animation.interpolate(.5)
        expected = m.ImageMobject(pixels(PURPLE), height=2).shift(m.DOWN)
        self.assertEqual(capture(obj).png(), capture(expected).png())
        self.assertEqual(seen, [0, 0, .5])
        animation.finish()
        np.testing.assert_array_equal(obj.get_pixel_array(), pixels(PURPLE))
        np.testing.assert_allclose(obj.get_center(), m.DOWN, atol=1e-6)

    def test_textured_surface_and_mesh_chains_keep_light_dark_materials(self):
        for obj in (m.TexturedSurface(m.Surface(resolution=(2, 2)), pixels(RED), pixels(GREEN)),
                    m.TexturedGeometry(mesh(), pixels(RED))):
            for setter in ('set_textures', 'set_pixel_array'):
                obj.set_pixel_array(pixels(RED), pixels(GREEN))
                before = obj.get_points().copy()
                builder = obj.animate(rate_func=m.linear)
                getattr(builder, setter)(pixels(BLUE)).shift(m.RIGHT)
                animation = builder.build()
                animation.begin()
                animation.interpolate(.5)
                np.testing.assert_array_equal(obj.get_pixel_array(), pixels(PURPLE))
                np.testing.assert_array_equal(obj.get_pixel_array(dark=True), pixels(CYAN))
                np.testing.assert_allclose(obj.get_points(), before + .5 * m.RIGHT, atol=1e-6)
                animation.finish()
                np.testing.assert_array_equal(obj.get_pixel_array(), pixels(BLUE))
                with self.assertRaises(ValueError):
                    obj.get_pixel_array(dark=True)
                self.assertEqual(obj.num_textures, 1)

    def test_direct_begin_middle_finish_has_independent_expected_colors(self):
        before = self.obj.data.copy()
        animation = self.animation()
        animation.begin()
        np.testing.assert_array_equal(self.obj.get_pixel_array(), pixels(RED))
        animation.interpolate(.5)
        np.testing.assert_array_equal(self.obj.get_pixel_array(), pixels(PURPLE))
        animation.finish()
        np.testing.assert_array_equal(self.obj.get_pixel_array(), pixels(BLUE))
        np.testing.assert_array_equal(self.obj.data, before)
        self.assertFalse(self.obj._is_updating_suspended())
        self.assertIsNone(animation._raster_plan)
        animation.finish()  # successful completion is idempotent

    def test_target_is_frozen_at_construction_and_start_is_captured_at_begin(self):
        data = pixels(BLUE)
        animation = RasterTransition(self.obj, data, rate_func=m.linear)
        data[:] = RED
        self.obj.set_pixel_array(pixels(GREEN))
        animation.begin()
        np.testing.assert_array_equal(self.obj.get_pixel_array(), pixels(GREEN))
        animation.interpolate(.5)
        np.testing.assert_array_equal(self.obj.get_pixel_array(), pixels(CYAN))
        animation.finish()
        np.testing.assert_array_equal(self.obj.get_pixel_array(), pixels(BLUE))

    def test_encoded_target_and_missing_source_file_are_not_reopened_during_play(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)/'end.png'
            encoded = capture(m.ImageMobject(pixels(BLUE))).png()
            path.write_bytes(encoded)
            animation = RasterTransition(self.obj, path, rate_func=m.linear)
            path.write_bytes(b'not an image any more')
        animation.begin(); animation.finish()
        expected = m._RasterImage.decode(encoded)
        self.assertEqual(self.obj.get_pixel_array().tobytes(), expected.pixels())
        self.assertEqual(self.obj.image_path, str(path))  # informational source, not live storage

    def test_builder_forwards_duration_easing_final_alpha_and_remover(self):
        builder = self.obj.animate(run_time=.5, rate_func=m.linear, final_alpha_value=.5,
                                   remover=True).set_pixel_array(pixels(BLUE))
        animation = builder.build()
        self.assertEqual(animation.run_time, .5)
        self.assertIs(animation.rate_func, m.linear)
        scene = m.Scene(); scene.add(self.obj)
        scene.play(builder)
        self.assertAlmostEqual(scene.time, .5)
        np.testing.assert_array_equal(self.obj.get_pixel_array(), pixels(PURPLE))
        self.assertNotIn(self.obj, scene.mobjects)
        self.assertIsNone(animation._raster_plan)

    def test_time_span_and_rate_function_use_the_shared_normalization_once(self):
        observed = []
        def rate(alpha):
            observed.append(float(alpha))
            return alpha
        animation = RasterTransition(self.obj, pixels(BLUE), run_time=2,
                                     time_span=(.5, 1.5), rate_func=rate)
        animation.begin()
        animation.interpolate(.25)
        np.testing.assert_array_equal(self.obj.get_pixel_array(), pixels(RED))
        animation.interpolate(.5)
        np.testing.assert_array_equal(self.obj.get_pixel_array(), pixels(PURPLE))
        animation.interpolate(.75)
        np.testing.assert_array_equal(self.obj.get_pixel_array(), pixels(BLUE))
        self.assertEqual(observed, [0, 0, .5, 1])
        animation.finish()

    def test_there_and_back_finishes_at_the_start_material_not_forced_end(self):
        animation = RasterTransition(self.obj, pixels(BLUE), rate_func=m.there_and_back)
        saved = self.obj.copy()
        animation.begin(); animation.interpolate(.5)
        np.testing.assert_array_equal(self.obj.get_pixel_array(), pixels(BLUE))
        animation.finish()
        self.assertTrue(m._raster_images_equal(self.obj, saved))

    def test_new_dimensions_do_not_reset_geometry_views_or_opacity(self):
        self.obj.rotate(.3).shift((1,.2,0)).set_opacity(.4)
        scene = m.Scene(); scene.add(self.obj)
        view, before = self.obj.data, self.obj.data.copy()
        animation = RasterTransition(self.obj, pixels(BLUE, (3, 2)), rate_func=m.linear)
        animation.begin(); animation.interpolate(.5)
        self.assertEqual((self.obj.pixel_width,self.obj.pixel_height), (3,3))
        animation.finish()
        self.assertEqual((self.obj.pixel_width,self.obj.pixel_height), (2,3))
        np.testing.assert_array_equal(self.obj.data, before)
        np.testing.assert_array_equal(view, before)
        self.assertEqual(scene.time, 0)

    def test_surface_and_mesh_builders_interpolate_complete_light_dark_pairs(self):
        for obj in (m.TexturedSurface(m.Surface(resolution=(2,2)), pixels(RED), pixels(GREEN)),
                    m.TexturedGeometry(mesh(), pixels(RED))):
            obj.set_pixel_array(pixels(RED), pixels(GREEN))
            before = obj.data.copy()
            # Test both method override front doors, with explicit timing.
            for method in ('set_textures','set_pixel_array'):
                obj.set_pixel_array(pixels(RED), pixels(GREEN))
                animation = getattr(obj.animate(rate_func=m.linear), method)(pixels(BLUE)).build()
                animation.begin(); animation.interpolate(.5)
                np.testing.assert_array_equal(obj.get_pixel_array(), pixels(PURPLE))
                np.testing.assert_array_equal(obj.get_pixel_array(dark=True), pixels(CYAN))
                animation.finish()
                np.testing.assert_array_equal(obj.get_pixel_array(), pixels(BLUE))
                with self.assertRaises(ValueError): obj.get_pixel_array(dark=True)
                self.assertEqual(obj.num_textures,1)
                np.testing.assert_array_equal(obj.data,before)

    def test_begin_reads_native_dark_pair_even_if_python_metadata_is_stale(self):
        obj = m.TexturedSurface(m.Surface(resolution=(2,2)),pixels(RED),pixels(GREEN))
        obj.num_textures = 1
        animation = self.animation(obj)
        animation.begin(); animation.interpolate(.5)
        self.assertEqual(obj.num_textures,2)
        np.testing.assert_array_equal(obj.get_pixel_array(dark=True),pixels(CYAN))
        animation.abort()

    def test_succession_captures_the_previous_transition_end_just_in_time(self):
        first = self.animation(run_time=.25)
        second = self.animation(end=GREEN, run_time=.25)
        observations = []
        original = second.begin
        def begin():
            observations.append(self.obj.get_pixel_array().copy())
            return original()
        second.begin = begin
        scene=m.Scene();scene.add(self.obj)
        scene.play(m.Succession(first,second))
        self.assertEqual(len(observations),1)
        np.testing.assert_array_equal(observations[0],pixels(BLUE))
        np.testing.assert_array_equal(self.obj.get_pixel_array(),pixels(GREEN))
        self.assertAlmostEqual(scene.time,.5)
        self.assertIsNone(first._raster_plan);self.assertIsNone(second._raster_plan)

    def test_preexisting_suspension_is_preserved_and_frozen_copies_do_not_tick(self):
        ticks=[]
        self.obj.add_updater(lambda obj,dt:ticks.append(dt))
        self.obj.suspend_updating()
        before=len(ticks)
        animation=self.animation()
        animation.begin();animation.update_mobjects(.2);animation.finish()
        self.assertEqual(len(ticks),before)
        self.assertTrue(self.obj._is_updating_suspended())
        self.obj.resume_updating(call_updater=False)

    def test_live_updaters_observe_post_interpolation_material_on_the_scene_clock(self):
        observed=[]
        self.obj.add_updater(lambda obj,dt: observed.append(obj.get_pixel_array().copy()) if dt>0 else None)
        scene=m.Scene();scene.add(self.obj)
        scene.play(self.animation(run_time=.5,suspend_mobject_updating=False))
        self.assertGreater(len(observed),1)
        self.assertTrue(any(np.any(value!=pixels(RED)) and np.any(value!=pixels(BLUE)) for value in observed))
        self.assertAlmostEqual(scene.time,.5)

    def test_failed_rate_preserves_last_published_image_and_releases_transients(self):
        error=ValueError('rate failure')
        def rate(alpha):
            if alpha>.5: raise error
            return alpha
        animation=RasterTransition(self.obj,pixels(BLUE),rate_func=rate)
        animation.begin();animation.interpolate(.5)
        with self.assertRaises(ValueError) as caught: animation.interpolate(.75)
        self.assertIs(caught.exception,error)
        np.testing.assert_array_equal(self.obj.get_pixel_array(),pixels(PURPLE))
        self.assertFalse(self.obj._is_updating_suspended())
        self.assertIsNone(animation._raster_plan)
        animation.abort()

    def test_family_failure_after_preparation_releases_decoded_plan(self):
        animation = self.animation()
        original = self.obj.get_family
        error = ValueError('authored family failure')
        def fail(): raise error
        self.obj.get_family = fail
        try:
            with self.assertRaises(ValueError) as caught: animation.begin()
            self.assertIs(caught.exception, error)
            self.assertIsNone(animation._raster_plan)
            self.assertFalse(self.obj._is_updating_suspended())
        finally:
            self.obj.get_family = original

    def test_nonfinite_rate_is_rejected_without_publishing_a_candidate(self):
        animation=RasterTransition(self.obj,pixels(BLUE),rate_func=lambda a:float('nan'))
        with self.assertRaisesRegex(ValueError,'finite'):animation.begin()
        self.assertFalse(self.obj._is_updating_suspended())
        self.assertIsNone(animation._raster_plan)
        np.testing.assert_array_equal(self.obj.get_pixel_array(),pixels(RED))

    def test_input_failure_and_reentry_preserve_live_material_before_begin(self):
        error=ValueError('input failure')
        class Bad:
            def __array__(self,*args,**kwargs): raise error
        for method in ('set_image','set_pixel_array'):
            with self.assertRaises(ValueError) as caught: getattr(self.obj.animate,method)(Bad())
            self.assertIs(caught.exception,error)
        obj=self.obj
        class Reenter:
            def __array__(self,*args,**kwargs):
                obj.set_pixel_array(pixels(GREEN))
                return pixels(BLUE)
        with self.assertRaisesRegex(RuntimeError,'reenter'): RasterTransition(obj,Reenter())
        for material_first in (True, False):
            with self.assertRaisesRegex(RuntimeError, 'reenter'):
                if material_first:
                    obj.animate.set_pixel_array(Reenter()).shift(m.RIGHT)
                else:
                    obj.animate.shift(m.RIGHT).set_pixel_array(Reenter())
        np.testing.assert_array_equal(obj.get_pixel_array(),pixels(RED))

    def test_copy_before_and_during_play_owns_independent_objects_and_frozen_materials(self):
        animation=self.animation()
        detached=animation.copy()
        self.assertIsNot(detached.mobject,self.obj)
        detached.begin();detached.finish()
        np.testing.assert_array_equal(self.obj.get_pixel_array(),pixels(RED))
        animation.begin();animation.interpolate(.5)
        live_copy=copy.deepcopy(animation)
        self.assertIsNot(live_copy.mobject,self.obj)
        live_copy.interpolate(1)
        np.testing.assert_array_equal(live_copy.mobject.get_pixel_array(),pixels(BLUE))
        np.testing.assert_array_equal(self.obj.get_pixel_array(),pixels(PURPLE))
        live_copy.abort();animation.abort()

    def test_checkpoint_and_frozen_png_survive_transition_and_restore_original_pixels(self):
        scene=m.Scene();scene.add(self.obj)
        state=scene.get_state();old=self.obj.copy();png=capture(self.obj).png()
        scene.play(self.animation(run_time=.2))
        self.assertFalse(state.mobjects_match(scene.get_state()))
        self.assertNotEqual(capture(self.obj).png(),png)
        self.assertEqual(capture(old).png(),png)
        state.restore_scene(scene)
        np.testing.assert_array_equal(self.obj.get_pixel_array(),pixels(RED))
        self.assertEqual(scene.time,0)

    def test_cancelled_native_output_never_publishes_a_partial_movie(self):
        error=RuntimeError('cancel transition')
        def rate(alpha):
            if alpha>.5:raise error
            return alpha
        scene=m.Scene()
        animation=RasterTransition(self.obj,pixels(BLUE),rate_func=rate,run_time=1)
        with tempfile.TemporaryDirectory() as directory:
            target=Path(directory)/'frames'
            with self.assertRaises(RuntimeError) as caught:
                with scene.render_session(target,format='png_sequence',resolution=(48,32),fps=8,threads=4):
                    scene.add(self.obj);scene.play(animation)
            self.assertIs(caught.exception,error)
            self.assertFalse(target.exists())
        self.assertIsNone(animation._raster_plan)
        self.assertFalse(self.obj._is_updating_suspended())
        np.testing.assert_array_equal(self.obj.get_pixel_array(),pixels(PURPLE))

    def test_raster_transition_can_share_a_play_with_native_placement(self):
        before = self.obj.get_center().copy()
        scene = m.Scene(); scene.add(self.obj)
        scene.play(self.animation(), self.obj.animate.shift((1,0,0)), run_time=.5, rate_func=m.linear)
        np.testing.assert_allclose(self.obj.get_center(), before+(1,0,0), atol=1e-6)
        np.testing.assert_array_equal(self.obj.get_pixel_array(), pixels(BLUE))
        self.assertFalse(self.obj._is_updating_suspended())
        self.assertEqual(scene.time, .5)

    def test_other_animation_overrides_share_options_without_reconstruction(self):
        # Local subclass prevents a test-only hook escaping to another suite.
        class Custom(m.ImageMobject):
            def custom(self): return self
        owned = m.Animation(self.obj, run_time=7)
        Custom.custom._override_animate = lambda obj: owned
        instance = Custom(pixels(RED))
        self.assertIs(instance.animate.custom().build(), owned)
        self.assertEqual(owned.run_time, 7)
        self.assertIs(instance.animate(run_time=.5).custom().build(), owned)
        self.assertEqual(owned.run_time, .5)
        with self.assertRaises(NotImplementedError):
            instance.animate.custom().shift((1, 0, 0))
        with self.assertRaises(NotImplementedError):
            instance.animate.shift((1, 0, 0)).custom()
        with self.assertRaises(NotImplementedError):
            instance.animate.set_pixel_array(pixels(BLUE)).custom()

    def test_authored_raster_override_is_not_replaced_by_method_chaining(self):
        class Custom(m.ImageMobject):
            def set_pixel_array(self, value):
                return super().set_pixel_array(value)

        calls = []
        owned = m.Animation(self.obj, run_time=7)

        def override(obj, value):
            calls.append((obj, value))
            return owned

        Custom.set_pixel_array._override_animate = override
        obj = Custom(pixels(RED))
        data = pixels(BLUE)
        builder = obj.animate.set_pixel_array(data)
        self.assertIs(builder.build(), owned)
        self.assertIs(calls[0][0], obj)
        self.assertIs(calls[0][1], data)
        with self.assertRaises(NotImplementedError):
            builder.shift(m.RIGHT)
        with self.assertRaises(NotImplementedError):
            obj.animate.shift(m.RIGHT).set_pixel_array(data)
        self.assertEqual(len(calls), 1)

    def test_rebuilding_active_raster_refuses_before_options_or_plan_change(self):
        builder = self.obj.animate(run_time_frames=4, rate_func=m.linear).set_pixel_array(pixels(BLUE))
        animation = builder.build()
        animation.token = token = object()
        animation.begin(); animation.interpolate(.5)
        plan = animation._raster_plan
        target = self.obj.target
        target_records, target_pixels = target.data.copy(), target.get_pixel_array()
        with self.assertRaisesRegex(RuntimeError, "active raster"):
            builder.shift(m.RIGHT)
        self.assertIs(builder.overridden_animation, animation)
        np.testing.assert_array_equal(target.data, target_records)
        np.testing.assert_array_equal(target.get_pixel_array(), target_pixels)
        builder.anim_args["run_time_frames"] = 9
        with self.assertRaisesRegex(RuntimeError, "active raster"):
            builder.build()
        self.assertEqual(animation.run_time_frames, 4)
        self.assertIs(animation._raster_plan, plan)
        self.assertIs(animation.token, token)
        np.testing.assert_array_equal(self.obj.get_pixel_array(), pixels(PURPLE))
        animation.finish()
        self.assertIs(builder.build(), animation)
        self.assertEqual(animation.run_time_frames, 9)
        self.assertIs(animation.token, token)

    def test_chained_material_and_motion_render_exact_frames_across_worker_counts(self):
        all_frames = []
        colors = ((225, 0, 137, 255), PURPLE, (137, 0, 225, 255), BLUE)
        with tempfile.TemporaryDirectory() as directory:
            for threads, material_first in ((1, True), (4, False)):
                obj = m.ImageMobject(pixels(RED), height=2).shift(m.LEFT)
                scene = m.Scene()
                with scene.render_session(Path(directory) / str(threads), format='png_sequence',
                                          resolution=(48, 32), fps=8, threads=threads) as session:
                    expected = []
                    for index, color in enumerate(colors, 1):
                        alpha = index / 4
                        witness = m.ImageMobject(pixels(color), height=2)
                        witness.shift((-1 + 2 * alpha) * m.RIGHT).set_opacity(1 - .5 * alpha)
                        expected.append(scene.camera.capture_snapshot(witness).pixels())
                    scene.add(obj)
                    builder = obj.animate(run_time_frames=4, rate_func=m.linear, remover=True)
                    if material_first:
                        builder.set_pixel_array(pixels(BLUE)).shift(2 * m.RIGHT).set_opacity(.5)
                    else:
                        builder.shift(2 * m.RIGHT).set_opacity(.5).set_pixel_array(pixels(BLUE))
                    scene.play(builder)
                    self.assertNotIn(obj, scene.mobjects)
                    self.assertEqual(scene.time, .5)
                frames = [path.read_bytes() for path in sorted(session.result.destination.glob('*.png'))]
                self.assertEqual(session.result.frame_count, 4)
                self.assertEqual([m._RasterImage.decode(data).pixels() for data in frames], expected)
                all_frames.append(frames)
        self.assertEqual(all_frames[0], all_frames[1])

    def test_pixel_frames_match_frozen_captures_at_one_four_and_sixteen_threads(self):
        all_frames=[]
        with tempfile.TemporaryDirectory() as directory:
            for threads in (1,4,16):
                obj=m.ImageMobject(pixels(RED),height=2);scene=m.Scene();expected=[]
                obj.add_updater(lambda mob,dt: expected.append(scene.camera.capture_snapshot(mob).pixels()) if dt>0 else None)
                with scene.render_session(Path(directory)/str(threads),format='png_sequence',
                                          resolution=(48,32),fps=8,threads=threads) as session:
                    scene.add(obj)
                    scene.play(RasterTransition(obj,pixels(BLUE),run_time=.5,rate_func=m.linear,
                                                suspend_mobject_updating=False))
                    obj.clear_updaters();obj.set_pixel_array(pixels(GREEN))
                frames=[path.read_bytes() for path in sorted(session.result.destination.glob('*.png'))]
                self.assertEqual(len(frames),4)
                self.assertEqual(len(set(frames)),4)
                self.assertEqual([m._RasterImage.decode(data).pixels() for data in frames],expected)
                all_frames.append(frames)
        self.assertEqual(all_frames[0],all_frames[1]);self.assertEqual(all_frames[1],all_frames[2])


if globals().get('_fmn_raster_chaining_only', False):
    suite = unittest.TestSuite(RasterAnimationTests(name) for name in (
        'test_public_type_and_builder_preserve_native_class_and_alias_identity',
        'test_material_setters_chain_with_geometry_and_opacity_in_both_orders',
        'test_chaining_freezes_input_once_and_captures_current_start_at_begin',
        'test_chained_path_easing_time_span_and_final_alpha_share_transform_clock',
        'test_textured_surface_and_mesh_chains_keep_light_dark_materials',
        'test_input_failure_and_reentry_preserve_live_material_before_begin',
        'test_other_animation_overrides_share_options_without_reconstruction',
        'test_authored_raster_override_is_not_replaced_by_method_chaining',
        'test_rebuilding_active_raster_refuses_before_options_or_plan_change',
        'test_chained_material_and_motion_render_exact_frames_across_worker_counts',
    ))
else:
    suite = unittest.TestSuite(
        unittest.defaultTestLoader.loadTestsFromTestCase(case)
        for case in (RasterAnimationTests, GifPlaybackTests)
    )
result = unittest.TextTestRunner(verbosity=2).run(suite)
if not result.wasSuccessful():
    raise AssertionError('native raster animation acceptance failed')
_fmn_raster_chaining_checks = result.testsRun
