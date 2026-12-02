"""Real native NumberLine hooks, factory-produced ticks and sampled output."""
from pathlib import Path
import sys
import tempfile
import unittest

import numpy as np
import manimlib as m


class NumberLineLifecycleTests(unittest.TestCase):
    def test_historical_tick_phase_center_and_selected_labels(self):
        line = m.NumberLine(x_min=-.3, x_max=2.25, tick_frequency=.5,
                            number_at_center=1, include_numbers=True, numbers_to_show=[0, 2])
        np.testing.assert_allclose(line.n2p(1), m.ORIGIN, atol=1e-6)
        np.testing.assert_allclose(line.get_tick_range(), [0, .5, 1, 1.5, 2])
        self.assertEqual(len(line.numbers), 2)
        offset = m.NumberLine(x_min=-.3, x_max=2, tick_frequency=.5, leftmost_tick=.25)
        np.testing.assert_allclose(offset.get_tick_range(), [.25, .75, 1.25, 1.75])
        for tick, x in zip(offset.tick_marks, offset.get_tick_range(), strict=True):
            np.testing.assert_allclose(tick.get_center(), offset.n2p(x), atol=1e-6)

    def test_hooks_run_once_before_public_factories(self):
        class Custom(m.NumberLine):
            def init_data(self):
                self.events = ['data']
                self.range_seen = self.x_range
                super().init_data()
            def init_points(self):
                self.events.append('points')
                super().init_points()
            def init_uniforms(self):
                self.events.append('uniforms')
                super().init_uniforms()
            def init_colors(self):
                self.events.append('colors')
                super().init_colors()
            def add_ticks(self):
                self.events.append('ticks')
                return super().add_ticks()
            def add_numbers(self, *args, **kwargs):
                self.events.append('numbers')
                return super().add_numbers(*args, **kwargs)
        line = Custom((-1, 1), include_numbers=True)
        self.assertEqual(line.events, ['data', 'points', 'uniforms', 'colors', 'ticks', 'numbers'])
        self.assertEqual(line.range_seen, (-1., 1., 1.))
        self.assertEqual(len(line.numbers), 3)

    def test_asymmetric_range_is_centered_then_maps_by_live_endpoints(self):
        line = m.NumberLine((-2, 4), unit_size=2, include_ticks=False)
        np.testing.assert_allclose(line.get_center(), m.ORIGIN)
        np.testing.assert_allclose(line.n2p([-2, 0, 4]), [[-6, 0, 0], [-2, 0, 0], [6, 0, 0]])
        line.rotate(m.PI / 2).shift(m.RIGHT)
        np.testing.assert_allclose(line.n2p(0), [1, -2, 0], atol=1e-6)
        self.assertAlmostEqual(line.p2n([1, 6, 0]), 4)

    def test_vintage_axis_scale_is_retained_after_live_transforms(self):
        axes = m.Axes((-4, 4), (-2, 2), width=14, height=7)
        for axis in (axes.x_axis, axes.y_axis):
            self.assertAlmostEqual(axis.unit_size, 1.75)
        axes.scale(2)
        self.assertAlmostEqual(axes.x_axis.unit_size, 1.75)
        self.assertAlmostEqual(axes.x_axis.get_unit_size(), 3.5)
        line = m.NumberLine((0, 4), unit_size=2)
        self.assertEqual(line.unit_size, 2)
        self.assertAlmostEqual(line.get_length(), 8)

    def test_vintage_component_overrides_drive_geometry_and_ticks(self):
        line = m.NumberLine(x_min=0, x_max=9)
        np.testing.assert_array_equal(line.get_tick_range(), np.arange(10))
        self.assertIs(line.tick_marks, line.get_tick_marks())
        for number, tick in enumerate(line.tick_marks):
            np.testing.assert_allclose(tick.get_center(), line.n2p(number), atol=1e-6)
        line.add_ticks()
        self.assertIs(line.tick_marks, line.ticks)
        line = m.NumberLine((-5, 5, 2), x_min=1, x_step=.5, unit_size=3)
        self.assertEqual(line.x_range, (1, 5, .5))
        self.assertAlmostEqual(line.get_length(), 12)
        with self.assertRaises(ValueError):
            m.NumberLine((0, 1), x_min=2)
        with self.assertRaises(ValueError):
            m.NumberLine(x_step=0)

    def test_custom_record_lanes_and_children_survive(self):
        class Custom(m.NumberLine):
            data_dtype = m.VMobject.data_dtype + [('mass', 1)]
            def init_data(self):
                super().init_data()
                self.decoration = m.Dot()
                self.add(self.decoration)
            def init_points(self):
                super().init_points()
                self.data['mass'][:] = 7
            def init_uniforms(self):
                super().init_uniforms()
                self.uniforms['fixed_in_frame'] = 1
        line = Custom((-1, 1))
        self.assertIn(line.decoration, line.submobjects)
        np.testing.assert_allclose(line.data['mass'], 7)
        self.assertEqual(line.uniforms['fixed_in_frame'], 1)
        before = line.get_points().copy()
        scene = m.Scene(); scene.add(line)
        scene.play(line.animate.shift(m.RIGHT), run_time=1/30, rate_func=m.linear)
        np.testing.assert_allclose(line.get_points(), before + m.RIGHT)
        np.testing.assert_allclose(line.data['mass'], 7)

    def test_init_points_override_controls_actual_shape(self):
        class Custom(m.NumberLine):
            def init_points(self):
                self.set_points_as_corners([[-1,0,0],[0,1,0],[1,0,0]])
        line = Custom((-1,1), include_ticks=False)
        self.assertEqual(line.get_num_points(), 5)
        self.assertAlmostEqual(line.get_height(), 1)

    def test_factory_identity_and_big_ticks(self):
        made = []
        class Custom(m.NumberLine):
            def get_tick_range(self):
                return iter([-1, 0, 1])
            def get_tick(self, x, size=None):
                tick = super().get_tick(x, size)
                tick.shift(m.UP).set_color(m.RED)
                made.append(tick)
                return tick
        line = Custom((-1,1), big_tick_numbers=np.array([0]), tick_size=.2, longer_tick_multiple=3)
        self.assertEqual(list(line.ticks), made)
        np.testing.assert_allclose([x.get_height() for x in made], [.4,1.2,.4], atol=1e-6)
        np.testing.assert_allclose([x.get_center()[1] for x in made], 1)
        self.assertTrue(all(x.get_stroke_color()==m.RED for x in made))

    def test_live_tip_and_step_control_tick_range(self):
        line = m.NumberLine((-1,1), include_ticks=False)
        line.x_step = .5; line.include_tip = True
        np.testing.assert_array_equal(line.get_tick_range(), [-1,-.5,0,.5])
        line.include_tip = False
        np.testing.assert_array_equal(line.get_tick_range(), [-1,-.5,0,.5,1])

    def test_tip_config_is_not_limited_to_a_square(self):
        line = m.NumberLine((-1,1), include_tip=True, include_ticks=False,
                            tip_config={'width':.15, 'length':.3})
        self.assertTrue(line.has_tip())
        self.assertAlmostEqual(line.tip.get_width(), .3, places=6)
        self.assertAlmostEqual(line.tip.get_height(), .15, places=6)

    def test_style_aliases_and_custom_uniforms(self):
        line = m.NumberLine((-1,1), color=m.RED, stroke_color=m.GREEN, stroke_width=6,
                            include_ticks=False, flat_stroke=True)
        self.assertEqual(line.get_stroke_color(), m.GREEN)
        self.assertAlmostEqual(line.get_stroke_width(), 6)
        self.assertTrue(line.get_flat_stroke())

    def test_width_does_not_scale_the_tick_lengths(self):
        line = m.NumberLine((-1,1), width=10, unit_size=3, tick_size=.125)
        self.assertAlmostEqual(line.get_length(),10)
        self.assertTrue(all(np.isclose(x.get_length(), .25) for x in line.ticks))

    def test_failure_keeps_existing_tick_group_and_original_exception(self):
        line = m.NumberLine((-1,1)); previous = line.ticks; family = list(line.submobjects)
        error = RuntimeError('authored tick failure'); calls=[]
        def tick(x,size):
            calls.append(x)
            if x == 0: raise error
            return m.Line(m.DOWN, m.UP)
        line.get_tick = tick
        with self.assertRaises(RuntimeError) as caught: line.add_ticks()
        self.assertIs(caught.exception,error)
        self.assertIs(line.ticks,previous)
        self.assertEqual(list(line.submobjects),family)
        self.assertEqual(calls,[-1,0])

    def test_foreign_shared_or_invalid_factory_results_refuse_without_adoption(self):
        line=m.NumberLine((-1,1)); original=list(line.submobjects)
        foreign=m.Line(); scene=m.Scene(); scene.add(foreign)
        for factory in (lambda *a:foreign,lambda *a:line,lambda *a:None):
            line.get_tick=factory
            with self.assertRaises((ValueError,TypeError)): line.add_ticks()
            self.assertEqual(list(line.submobjects),original)
        shared=m.Line();line.get_tick=lambda *a:shared
        with self.assertRaises(ValueError):line.add_ticks()
        self.assertEqual(list(line.submobjects),original)

    def test_budgets_refuse_before_subclass_callbacks(self):
        calls=[]
        class Custom(m.NumberLine):
            def init_points(self):calls.append('points');super().init_points()
        for args in [dict(x_range=(0,1,1e-20)),dict(big_tick_spacing=1e-20),
                     dict(tick_size=float('nan')),dict(x_range=(1,1)),dict(width=-1)]:
            with self.subTest(args=args),self.assertRaises(ValueError):Custom(**args)
        self.assertEqual(calls,[])

    def test_unit_interval_and_axes_use_public_number_line(self):
        class Custom(m.UnitInterval):
            def init_points(self):self.called=True;super().init_points()
        unit=Custom();self.assertTrue(unit.called)
        self.assertAlmostEqual(unit.get_length(),10)
        self.assertEqual(len(unit.get_tick_range()),11)
        class Axis(m.NumberLine):
            def get_tick(self,x,size=None):return super().get_tick(x,size).set_color(m.RED)
        class Axes(m.Axes):
            def create_axis(self,range_terms,axis_config,length):
                axis=Axis(range_terms,width=length,**axis_config);axis.shift(-axis.n2p(0));return axis
        axes=Axes(x_range=(-1,1),y_range=(-1,1))
        self.assertTrue(all(t.get_stroke_color()==m.RED for a in axes.get_axes() for t in a.ticks))

    def test_rendered_tick_hooks_match_independent_geometry_and_thread_count(self):
        def render(path,custom,threads):
            scene=m.Scene()
            with scene.render_session(path,format='png_sequence',resolution=(96,54),fps=4,threads=threads):
                if custom:
                    class RaisedTicks(m.NumberLine):
                        def get_tick(self,x,size=None):return super().get_tick(x,size).shift(.3*m.UP)
                    obj=RaisedTicks((-1,1),tick_size=.1)
                else:
                    obj=m.VGroup(m.Line(m.LEFT,m.RIGHT,stroke_width=2,color=m.DEFAULT_LIGHT_COLOR),*[
                        m.Line([x,.2,0],[x,.4,0],stroke_width=2,color=m.DEFAULT_LIGHT_COLOR) for x in [-1,0,1]])
                scene.add(obj);scene.play(obj.animate.shift(m.RIGHT),run_time=.5,rate_func=m.linear)
            return [f.read_bytes() for f in sorted(path.glob('*.png'))]
        root=Path(tempfile.mkdtemp(prefix='fmn-numberline-'))
        first=render(root/'one',True,1)
        self.assertEqual(first,render(root/'four',True,4))
        self.assertEqual(first,render(root/'expected',False,1))
        self.assertEqual(len(first),2);self.assertNotEqual(first[0],first[1])

    def _play_reading_roots(self, start, animation):
        # Read the roots every frame, as the CLI's public-update check does mid-play.
        scene = m.Scene()
        observer = m.Mobject()
        observer.add_updater(lambda mob, dt: list(scene.mobjects), call=False)
        scene.add(start, observer)
        scene.play(animation, run_time=1 / 15)
        scene.remove(observer)
        mobjects = list(scene.mobjects)
        return mobjects, [member for root in mobjects for member in root.get_family()]

    def test_numbered_lines_of_different_counts_transform_with_the_reference_structure(self):
        # fm-yynk's crash forms. Since 0caf2269 a Transform whose alignment inserts members into
        # a family with point-free members runs the host lifecycle, so these no longer reach the
        # engine's padding; the native case below keeps that path covered. Roots and
        # DecimalNumber/NumberLine counts measured on the pinned Reference (6199a00d).
        def numbered(end, width, axes):
            if axes:
                obj = m.Axes((0, end), (0, 3), width=width, height=3)
                obj.x_axis.add_numbers(font_size=24, excluding=[0])
            else:
                obj = m.NumberLine((0, end), width=width)
                obj.add_numbers(font_size=24, excluding=[0])
            return obj
        cases = (
            ("Transform", m.Transform, False, ["CameraFrame", "NumberLine"], 11, 1),
            ("TransformFromCopy", m.TransformFromCopy, False, ["CameraFrame", "NumberLine", "NumberLine"], 17, 2),
            ("Axes", m.Transform, True, ["CameraFrame", "Axes"], 11, 2),
        )
        for name, animation, axes, roots, decimals, lines in cases:
            with self.subTest(case=name):
                small, wide = numbered(6, 5, axes), numbered(11, 10, axes)
                mobjects, family = self._play_reading_roots(small, animation(small, wide))
                self.assertEqual([type(root).__name__ for root in mobjects], roots)
                self.assertEqual(sum(type(member).__name__ == "DecimalNumber" for member in family), decimals)
                self.assertEqual(sum(type(member).__name__ == "NumberLine" for member in family), lines)

    def test_native_pads_sourced_from_other_pads_keep_the_reference_structure(self):
        # fm-yynk: padding a nested family pads a pad's children from that pad's own (padded)
        # children, so one _adopt_padding_ghosts batch holds a pair whose source is an earlier
        # pair's still-uninstalled pad. Every member has points, so the play stays native.
        # Without the fix each case raises "'Dot' object has no attribute 'submobjects'".
        # Roots and counts measured on the pinned Reference (6199a00d) with this construction.
        def nest(children, dots, shift=0):
            root = m.Square(side_length=4).shift(shift * m.RIGHT)
            for i in range(children):
                circle = m.Circle(radius=0.5).shift((i - 1 + shift) * m.RIGHT)
                for j in range(dots):
                    circle.add(m.Dot(circle.get_center() + 0.2 * j * m.UP))
                root.add(circle)
            return root
        native = vars(sys.modules["manimlib.manimlib"])
        adopt = native["_adopt_padding_ghosts"]
        cases = (
            ("Transform", m.Transform, ["CameraFrame", "Square"], (1, 3, 6)),
            ("TransformFromCopy", m.TransformFromCopy, ["CameraFrame", "Square", "Square"], (2, 4, 7)),
            ("ReplacementTransform", m.ReplacementTransform, ["CameraFrame", "Square"], (1, 3, 6)),
        )
        for name, animation, roots, counts in cases:
            with self.subTest(case=name):
                small, wide = nest(1, 1), nest(3, 2, 1)
                play = animation(small, wide)
                self.assertFalse(native["_requires_python_animation"](play), "left the native route")
                chained = []
                def recording(pairs, adopt=adopt):
                    pads = {id(new) for _, new in pairs}
                    chained.append(any(id(old) in pads for old, _ in pairs))
                    return adopt(pairs)
                native["_adopt_padding_ghosts"] = recording
                try:
                    mobjects, family = self._play_reading_roots(small, play)
                finally:
                    native["_adopt_padding_ghosts"] = adopt
                self.assertTrue(any(chained), "no batch held a pad sourced from another pad")
                self.assertEqual([type(root).__name__ for root in mobjects], roots)
                self.assertEqual(tuple(sum(type(member).__name__ == kind for member in family)
                                       for kind in ("Square", "Circle", "Dot")), counts)


if __name__=='__main__':unittest.main()
