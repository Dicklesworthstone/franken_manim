"""Source-unedited SVGMobject rendering, ownership and paint-role acceptance."""
from __future__ import annotations
import copy
import importlib
import inspect
from pathlib import Path
import pickle
import tempfile
import unittest

import numpy as np
import manimlib as m

NESTED = '<svg><path fill="red" fill-rule="evenodd" d="M0 0H10V10H0Z M2 2H8V8H2Z"/></svg>'
DASHED = '<svg><path fill="none" stroke="red" stroke-width="6" stroke-dasharray="2 2" d="M0 0H10"/></svg>'
CLOSED = '<svg><path fill="blue" stroke="red" stroke-width="6" stroke-dasharray="3 2" d="M0 0H10V10H0Z"/></svg>'
MARKED = '''<svg><defs>
  <marker id="tip" markerUnits="userSpaceOnUse" orient="auto" overflow="visible">
    <path d="M0 0L-2 -1L-2 1Z" fill="context-stroke" stroke="none"/>
  </marker></defs>
  <path d="M0 2H10" fill="none" stroke="rgba(255,0,0,0.5)"
        stroke-opacity="0.4" stroke-width="4" marker-end="url(#tip)"/>
</svg>'''


def pixels(mob):
    return np.frombuffer(m.Camera(resolution=(128,72)).capture_snapshot(mob).pixels(), dtype=np.uint8).reshape(72,128,4)


def geometry(mob):
    return [np.asarray(obj.get_points()).copy() for obj in mob.family_members_with_points()]


def marker_refusal_sources():
    missing = MARKED.replace('marker-end="url(#tip)"', 'marker-end="url(#missing)"')
    # One authored move plus 1,026 lines has 1,025 interior marker sites,
    # including coincident vertices. Every marker spends an expansion.
    over_budget = MARKED.replace('marker-end=', 'marker-mid=').replace(
        'd="M0 2H10"', 'd="M0 2' + 'L1 2' * 1026 + '"',
    )
    return ((missing, '#missing'), (over_budget, 'use-expansion budget of 1024 exceeded'))


class SvgPaintIngressTests(unittest.TestCase):
    def test_markers_are_editable_native_children_with_context_stroke_pixels(self):
        actual = m.SVGMobject(svg_string=MARKED, width=6, stroke_width=None)
        self.assertEqual(len(actual), 2)
        host, marker = actual.submobjects
        for part in (host, marker):
            self.assertIsInstance(part, m.VMobjectFromSVGPath)
            self.assertIn(actual, part.parents)
            self.assertGreater(part.get_num_points(), 0)
        self.assertEqual(host.get_stroke_color().upper(), '#FF0000')
        self.assertAlmostEqual(host.get_stroke_opacity(), .2, places=6)
        self.assertEqual(marker.get_fill_color().upper(), '#FF0000')
        # context-stroke retains the color's alpha, independently of the
        # referencing path's stroke-opacity property.
        self.assertAlmostEqual(marker.get_fill_opacity(), .5, places=6)
        self.assertEqual(marker.get_stroke_opacity(), 0)
        expected = m.VGroup(
            m.Line((-3, 0, 0), (3, 0, 0), color='#FF0000',
                   stroke_width=4, stroke_opacity=.2),
            m.Polygon((3, 0, 0), (1.8, .6, 0), (1.8, -.6, 0))
             .set_fill('#FF0000', .5).set_stroke(width=0),
        )
        np.testing.assert_array_equal(pixels(actual), pixels(expected))

    def test_marker_children_survive_copy_save_restore_and_native_transform(self):
        obj = m.SVGMobject(svg_string=MARKED, width=6, stroke_width=None)
        before = pixels(obj)
        points = geometry(obj)
        for clone in (obj.copy(), copy.deepcopy(obj), pickle.loads(pickle.dumps(obj))):
            self.assertEqual(len(clone), 2)
            self.assertIsNot(clone[1], obj[1])
            clone[1].shift(m.UP).set_fill(m.BLUE, 1)
            self.assertFalse(np.array_equal(pixels(clone), before))
            np.testing.assert_array_equal(pixels(obj), before)
            self.assertEqual(len(geometry(obj)), len(points))
            for left, right in zip(points, geometry(obj)):
                np.testing.assert_array_equal(left, right)

        obj.save_state()
        obj[1].shift(m.UP).set_fill(m.BLUE, 1)
        obj.rotate(.25).shift(m.RIGHT)
        self.assertFalse(np.array_equal(pixels(obj), before))
        self.assertIs(obj.restore(), obj)
        np.testing.assert_array_equal(pixels(obj), before)

        scene = m.Scene()
        scene.add(obj)
        checkpoint = scene.get_state()
        target = obj.copy().rotate(.3).shift(m.UP)
        target[1].set_fill(m.GREEN, .8)
        scene.play(m.Transform(obj, target), run_time=.125)
        np.testing.assert_array_equal(pixels(obj), pixels(target))
        self.assertEqual(len(obj), 2)
        self.assertTrue(all(part._is_bound() for part in obj.submobjects))
        scene.restore_state(checkpoint)
        np.testing.assert_array_equal(pixels(obj), before)

    def test_marker_parts_and_bound_rebuild_fail_without_publishing_partial_families(self):
        obj = m.SVGMobject(svg_string=MARKED, width=6, stroke_width=None)
        scene = m.Scene()
        scene.add(obj)
        calls = []
        obj.add_updater(lambda mob, dt: calls.append(dt), call=False)
        kept = tuple(obj.submobjects)
        before = pixels(obj)
        points = geometry(obj)
        parts = obj.mobjects_from_svg_string(MARKED)
        self.assertEqual(len(parts), 2)
        self.assertTrue(all(not part._is_bound() and part.parents == [] for part in parts))
        self.assertAlmostEqual(parts[1].get_fill_opacity(), .5, places=6)
        self.assertEqual(tuple(obj.submobjects), kept)

        for source, message in marker_refusal_sources():
            obj.svg_string = source
            for operation in (lambda: obj.mobjects_from_svg_string(source), obj.init_svg_mobject):
                with self.subTest(message=message, operation=operation):
                    with self.assertRaisesRegex(ValueError, message):
                        operation()
                    self.assertEqual(tuple(obj.submobjects), kept)
                    self.assertTrue(obj._is_bound())
                    self.assertEqual(len(geometry(obj)), len(points))
                    for left, right in zip(points, geometry(obj)):
                        np.testing.assert_array_equal(left, right)
                    np.testing.assert_array_equal(pixels(obj), before)

        obj.svg_string = MARKED
        self.assertIsNone(obj.init_svg_mobject())
        self.assertEqual(tuple(obj.submobjects[:len(kept)]), kept)
        self.assertEqual(len(obj), len(kept) + 2)
        self.assertTrue(obj[-1]._is_bound())
        self.assertEqual(obj[-1].get_fill_color().upper(), '#FF0000')
        scene.wait(.125)
        self.assertTrue(calls)

    def test_marker_constructor_refusals_preserve_authored_init_data_children(self):
        captured = []

        class Authored(m.SVGMobject):
            def init_data(self):
                super().init_data()
                self.authored_child = m.Square(side_length=1)
                self.add(self.authored_child)

            def init_svg_mobject(self):
                captured.append((self, tuple(self.submobjects), geometry(self)))
                return super().init_svg_mobject()

        for source, message in marker_refusal_sources():
            with self.subTest(message=message), self.assertRaisesRegex(ValueError, message):
                Authored(svg_string=source, width=6, stroke_width=None)
            obj, kept, points = captured[-1]
            self.assertEqual(kept, (obj.authored_child,))
            self.assertEqual(tuple(obj.submobjects), kept)
            self.assertFalse(obj._is_bound())
            self.assertEqual(len(geometry(obj)), len(points))
            for left, right in zip(points, geometry(obj)):
                np.testing.assert_array_equal(left, right)
            self.assertNotIn('_fmn_svg_import_size', vars(obj))

    def test_evenodd_and_nonzero_have_distinct_native_pixels(self):
        evenodd=m.SVGMobject(svg_string=NESTED,height=4)
        nonzero=m.SVGMobject(svg_string=NESTED.replace('evenodd','nonzero'),height=4)
        a,b=pixels(evenodd),pixels(nonzero)
        np.testing.assert_array_equal(a[36,64,:3],[0,0,0])
        self.assertGreater(b[36,64,0],200)
        self.assertFalse(np.array_equal(a,b))

    def test_crossing_contours_have_symmetric_difference_not_union(self):
        src='<svg><path fill="white" fill-rule="evenodd" d="M0 0H6V4H0Z M3 0H9V4H3Z"/></svg>'
        actual=m.SVGMobject(svg_string=src,height=4)
        # Analytic result consists of two disjoint 3x4 rectangles.
        expected=m.VGroup(m.Rectangle(width=3,height=4).move_to((-3,0,0)),
                          m.Rectangle(width=3,height=4).move_to((3,0,0)))
        expected.set_fill(m.WHITE,1).set_stroke(width=0)
        np.testing.assert_array_equal(pixels(actual),pixels(expected))

    def test_dashes_render_as_independently_authored_native_lines(self):
        actual=m.SVGMobject(svg_string=DASHED,width=6,stroke_width=None)
        expected=m.VGroup(*(m.Line((a,0,0),(b,0,0),color="#ff0000",stroke_width=6)
                           for a,b in [(-3,-1.8),(-.6,.6),(1.8,3)]))
        np.testing.assert_array_equal(pixels(actual),pixels(expected))

    def test_constructor_channel_overrides_do_not_fill_stroke_fragments(self):
        actual=m.SVGMobject(svg_string=CLOSED,fill_color=m.GREEN,fill_opacity=.3,
                           stroke_opacity=.6,stroke_width=5)
        fill,*strokes=actual[0].submobjects
        self.assertAlmostEqual(fill.get_fill_opacity(),.3,places=6)
        self.assertEqual(fill.get_stroke_opacity(),0)
        self.assertTrue(strokes)
        for stroke in strokes:
            self.assertEqual(stroke.get_fill_opacity(),0)
            self.assertAlmostEqual(stroke.get_stroke_opacity(),.6,places=6)

    def test_later_styling_retains_hidden_fill_and_dash_geometry(self):
        a=m.SVGMobject(svg_string=CLOSED,stroke_width=0)
        a.set_stroke(width=6)
        b=m.SVGMobject(svg_string=CLOSED,stroke_width=6)
        np.testing.assert_array_equal(pixels(a),pixels(b))
        hidden=NESTED.replace('fill="red"','fill="red" fill-opacity="0"')
        a=m.SVGMobject(svg_string=hidden,height=4)
        a.set_fill(opacity=1)
        np.testing.assert_array_equal(pixels(a),pixels(m.SVGMobject(svg_string=NESTED,height=4)))

    def test_styling_through_parent_group_respects_each_native_paint_role(self):
        svg=m.SVGMobject(svg_string=CLOSED,stroke_width=None)
        ordinary=m.Square()
        group=m.VGroup(svg,ordinary)
        group.set_color(m.YELLOW,opacity=.5)
        group.set_rgba_array([[.2,.4,.6,.7]],name='fill_rgba',recurse=True)
        group.set_style(fill_rgba=[[.8,.4,.2,.8]],stroke_rgba=[[.2,.4,.8,.6]])
        fill,*strokes=svg[0].submobjects
        self.assertEqual(fill.get_stroke_opacity(),0)
        self.assertAlmostEqual(fill.get_fill_opacity(),.8,places=6)
        self.assertTrue(all(s.get_fill_opacity()==0 for s in strokes))
        self.assertAlmostEqual(ordinary.get_fill_opacity(),.8,places=6)
        self.assertAlmostEqual(ordinary.get_stroke_opacity(),.6,places=6)

    def test_parts_api_is_detached_and_does_not_mutate_a_live_receiver(self):
        obj=m.SVGMobject(svg_string=NESTED);scene=m.Scene();scene.add(obj)
        before=geometry(obj);children=list(obj.submobjects)
        parts=obj.mobjects_from_svg_string(DASHED)
        self.assertEqual(list(obj.submobjects),children)
        for a,b in zip(before,geometry(obj)):np.testing.assert_array_equal(a,b)
        self.assertEqual(len(parts),1)
        self.assertEqual(len(parts[0]),4)
        self.assertFalse(parts[0]._is_bound())
        self.assertEqual(parts[0].parents,[])
        self.assertEqual(scene.get_time(),0)

    def test_single_file_read_and_authored_resolver_dispatch(self):
        calls=[]
        case=self
        class Resolved(m.SVGMobject):
            file_name='authored.svg'
            def file_name_to_svg_string(self,name):
                case.assertIsInstance(self.svg_default,dict)
                case.assertEqual(self.path_string_config,{})
                self.get_points()  # Authored resolver sees initialized live state.
                calls.append(name)
                return NESTED if len(calls)==1 else '<svg><rect width="3" height="4"/></svg>'
        svg=Resolved()
        self.assertEqual(calls,['authored.svg'])
        self.assertEqual(svg.svg_string,NESTED)
        self.assertEqual(len(svg[0]),2)
        with tempfile.TemporaryDirectory() as temp:
            path=Path(temp)/'shape.svg';path.write_text(NESTED)
            actual=m.SVGMobject(path)
            np.testing.assert_array_equal(pixels(actual),pixels(m.SVGMobject(svg_string=NESTED)))

    def test_copy_pickle_and_checkpoint_retain_independent_paint_roles(self):
        source=m.SVGMobject(svg_string=CLOSED,stroke_width=None)
        before=pixels(source)
        for clone in (source.copy(),copy.deepcopy(source),pickle.loads(pickle.dumps(source))):
            clone.set_opacity(.3)
            self.assertTrue(all(s.get_fill_opacity()==0 for s in clone[0].submobjects[1:]))
            self.assertIsNot(clone[0],source[0])
            np.testing.assert_array_equal(pixels(source),before)
        scene=m.Scene();scene.add(source);state=scene.get_state()
        source.set_color(m.YELLOW).shift(m.RIGHT)
        scene.restore_state(state)
        np.testing.assert_array_equal(pixels(source),before)
        source.set_opacity(.3)
        self.assertTrue(all(s.get_fill_opacity()==0 for s in source[0].submobjects[1:]))

    def test_fade_and_builder_animation_preserve_holes_and_roles(self):
        obj=m.SVGMobject(svg_string=NESTED,height=4)
        expected=pixels(obj)
        scene=m.Scene();scene.play(m.FadeIn(obj),run_time=.125)
        np.testing.assert_array_equal(pixels(obj),expected)
        scene.play(obj.animate.set_opacity(.5),run_time=.125)
        self.assertEqual(obj[0][0].get_stroke_opacity(),0)
        self.assertEqual(obj[0][1].get_fill_opacity(),0)
        np.testing.assert_array_equal(pixels(obj)[36,64,:3],[0,0,0])
        self.assertGreater(scene.get_time(),0)

    def test_transform_and_svg_export_keep_native_paint_families(self):
        class Exported(m.Scene):
            def construct(self):
                self.obj=m.SVGMobject(svg_string=CLOSED,stroke_width=None)
                self.add(self.obj)
                self.play(self.obj.animate.rotate(.3).shift(m.RIGHT),run_time=.125)
        with tempfile.TemporaryDirectory() as temp:
            path=Path(temp)/'result.svg'
            scene=Exported()
            scene.render(path,format='svg',resolution=(128,72))
            self.assertTrue(all(s.get_fill_opacity()==0 for s in scene.obj[0].submobjects[1:]))
            text=path.read_text()
            self.assertIn('<svg',text)
            self.assertIn('<path',text)
            self.assertNotIn('stroke-dasharray',text)
            imported=m.SVGMobject(svg_string=text,stroke_width=None)
            self.assertGreater(len(imported),1)

    def test_refusals_leave_parts_receiver_unchanged(self):
        obj=m.SVGMobject(svg_string=NESTED);before=pixels(obj)
        for source in ('<svg><script/></svg>', '<!DOCTYPE svg><svg/>',
                       DASHED.replace('2 2','0 1'), DASHED.replace('2 2','1e-300 1e-300')):
            with self.assertRaises(ValueError):obj.mobjects_from_svg_string(source)
            np.testing.assert_array_equal(pixels(obj),before)

    def test_rebuild_keeps_scene_owner_and_rejects_bad_source_before_publication(self):
        obj=m.SVGMobject(svg_string=NESTED);scene=m.Scene();scene.add(obj)
        calls=[];obj.add_updater(lambda mob,dt:calls.append(dt),call=False)
        obj.svg_string=DASHED
        # Reference semantics (Ledger `same`): the rebuilt family is appended.
        kept=tuple(obj.submobjects);added=len(obj.mobjects_from_svg_string(DASHED))
        self.assertIsNone(obj.init_svg_mobject())
        self.assertTrue(obj._is_bound())
        self.assertEqual(tuple(obj.submobjects[:len(kept)]),kept)
        self.assertEqual(len(obj.submobjects),len(kept)+added)
        self.assertEqual(len(obj[len(kept)]),4)
        before=geometry(obj);children=tuple(obj.submobjects)
        obj.svg_string='<svg><script/></svg>'
        with self.assertRaises(ValueError):obj.init_svg_mobject()
        self.assertEqual(tuple(obj.submobjects),children)
        for a,b in zip(before,geometry(obj)):np.testing.assert_array_equal(a,b)
        scene.wait(.125);self.assertTrue(calls)

    def test_plain_svg_geometry_and_original_signature_remain_unchanged(self):
        src='<svg><rect width="4" height="3" fill="red"/><circle cx="8" cy="2" r="1" fill="blue"/></svg>'
        actual=m.SVGMobject(svg_string=src)
        raw=m.VMobject();specs=raw._build_svg_mobject(m._native_shell_factory,'',src)
        m._hang_native_children(raw,specs)
        raw.flip(m.RIGHT).set_stroke(width=0).center().set_height(2)
        np.testing.assert_array_equal(pixels(actual),pixels(raw))
        self.assertIs(importlib.import_module('manimlib.mobject.svg.svg_mobject').SVGMobject,m.SVGMobject)
        self.assertIn('svg_default',inspect.signature(m.SVGMobject).parameters)

    def test_import_defaults_yield_to_root_group_css_and_inline_styles(self):
        source = '''<svg stroke="orange">
          <style>.accent { fill: lime } #marked { fill: yellow }</style>
          <rect width="2" height="2"/>
          <g fill="blue"><rect x="3" width="2" height="2"/></g>
          <rect class="accent" x="6" width="2" height="2"/>
          <rect id="marked" style="fill:magenta" x="9" width="2" height="2"/>
          <rect fill="none" x="12" width="2" height="2"/>
        </svg>'''
        obj = m.SVGMobject(
            svg_string=source, stroke_width=None,
            svg_default={'fill_color': '#FF0000', 'stroke_color': '#008000',
                         'stroke_width': 3},
        )
        self.assertEqual(
            [part.get_fill_color().upper() for part in obj.submobjects[:4]],
            ['#FF0000', '#0000FF', '#00FF00', '#FF00FF'],
        )
        self.assertEqual(obj[4].get_fill_opacity(), 0)
        for part in obj:
            self.assertEqual(part.get_stroke_color().upper(), '#FFA500')
            self.assertAlmostEqual(part.get_stroke_width(), 3, places=6)
        self.assertEqual(obj.svg_string, source)

    def test_general_defaults_channel_defaults_and_constructor_overrides(self):
        source = '''<svg opacity="0.5">
          <rect width="2" height="2"/>
          <rect x="3" width="2" height="2" fill-opacity="0.6" stroke-opacity="0.2"/>
        </svg>'''
        defaults = {'color': '#FF0000', 'opacity': .8, 'fill_color': '#0000FF',
                    'fill_opacity': .4, 'stroke_width': 5}
        obj = m.SVGMobject(svg_string=source, svg_default=defaults, stroke_width=None)
        for part in obj:
            self.assertEqual(part.get_fill_color().upper(), '#0000FF')
            self.assertEqual(part.get_stroke_color().upper(), '#FF0000')
            self.assertAlmostEqual(part.get_stroke_width(), 5, places=6)
        self.assertAlmostEqual(obj[0].get_fill_opacity(), .2, places=6)
        self.assertAlmostEqual(obj[0].get_stroke_opacity(), .4, places=6)
        self.assertAlmostEqual(obj[1].get_fill_opacity(), .3, places=6)
        self.assertAlmostEqual(obj[1].get_stroke_opacity(), .1, places=6)

        overridden = m.SVGMobject(
            svg_string=source, svg_default=defaults,
            fill_color=m.YELLOW, fill_opacity=.9,
            stroke_color=m.GREEN, stroke_opacity=.7, stroke_width=6,
        )
        for part in overridden:
            self.assertEqual(part.get_fill_color(), m.YELLOW)
            self.assertEqual(part.get_stroke_color(), m.GREEN)
            self.assertAlmostEqual(part.get_fill_opacity(), .9, places=6)
            self.assertAlmostEqual(part.get_stroke_opacity(), .7, places=6)
            self.assertAlmostEqual(part.get_stroke_width(), 6, places=6)

    def test_partial_default_mapping_and_hash_seed_preserve_the_authored_recipe(self):
        source = '<svg><rect width="4" height="3"/></svg>'
        supplied = {'fill_color': '#123456'}
        obj = m.SVGMobject(svg_string=source, svg_default=supplied)
        expected = dict.fromkeys(('color', 'opacity', 'fill_color', 'fill_opacity',
                                  'stroke_width', 'stroke_color', 'stroke_opacity'))
        expected.update(supplied)
        self.assertEqual(supplied, {'fill_color': '#123456'})
        self.assertIsNot(obj.svg_default, supplied)
        self.assertEqual(obj.svg_default, expected)
        self.assertEqual(obj.generate_config_style_dict(), {'fill': '#123456'})
        self.assertEqual(obj.hash_seed, ('SVGMobject', expected, {}, source))
        supplied['fill_color'] = '#FFFFFF'
        self.assertEqual(obj.svg_default['fill_color'], '#123456')
        self.assertEqual(obj[0].get_fill_color().upper(), '#123456')

    def test_default_paints_build_evenodd_holes_and_native_dash_layers(self):
        source = '''<svg><path fill-rule="evenodd" stroke-dasharray="2 2"
          d="M0 0H10V10H0Z M2 2H8V8H2Z"/></svg>'''
        defaults = {'fill_color': '#FF0000', 'stroke_color': '#0000FF', 'stroke_width': 6}
        actual = m.SVGMobject(svg_string=source, svg_default=defaults,
                             height=4, stroke_width=None)
        explicit = source.replace('<path ', '<path fill="red" stroke="blue" stroke-width="6" ')
        expected = m.SVGMobject(svg_string=explicit, height=4, stroke_width=None)
        np.testing.assert_array_equal(pixels(actual), pixels(expected))
        np.testing.assert_array_equal(pixels(actual)[36, 64, :3], [0, 0, 0])
        fill, *strokes = actual[0].submobjects
        self.assertEqual(fill.get_stroke_opacity(), 0)
        self.assertGreater(len(strokes), 1)
        self.assertTrue(all(part.get_fill_opacity() == 0 for part in strokes))
        self.assertTrue(all(part.get_stroke_color().upper() == '#0000FF' for part in strokes))

    def test_authored_style_hook_runs_once_at_assembly_and_converts_values_once(self):
        source = '<svg><rect width="4" height="3"/></svg>'
        events = []
        case = self

        class PaintValue:
            def __str__(self):
                events.append('str')
                return 'red'

        class Hooked(m.SVGMobject):
            def file_name_to_svg_string(self, name):
                events.append('resolve')
                case.assertEqual(name, 'authored.svg')
                case.assertIn('stroke_color', self.svg_default)
                self.get_points()
                return source

            def init_svg_mobject(self):
                events.append('assembly')
                return super().init_svg_mobject()

            def generate_config_style_dict(self):
                events.append('styles')
                self.get_points()
                result = super().generate_config_style_dict()
                result['stroke'] = 'blue'
                return result

        value = PaintValue()
        obj = Hooked('authored.svg', svg_default={'fill_color': value}, stroke_width=None)
        self.assertEqual(events, ['resolve', 'assembly', 'styles', 'str'])
        self.assertIs(obj.svg_default['fill_color'], value)
        self.assertEqual(obj[0].get_fill_color().upper(), '#FF0000')
        self.assertEqual(obj[0].get_stroke_color().upper(), '#0000FF')
        self.assertEqual(obj.svg_string, source)
        events.clear()
        obj.mobjects_from_svg_string(source)
        self.assertEqual(events, ['styles', 'str'])
        events.clear()
        obj.init_svg_mobject()
        self.assertEqual(events, ['assembly', 'styles', 'str'])
        self.assertFalse(any(name.startswith('_fmn_svg') for name in vars(obj)))

    def test_live_parts_and_rebuild_use_changed_defaults_without_replacing_existing_children(self):
        source = '<svg><rect width="4" height="3"/></svg>'
        obj = m.SVGMobject(svg_string=source, svg_default={'fill_color': '#FF0000'},
                          stroke_width=None)
        scene = m.Scene()
        scene.add(obj)
        kept = tuple(obj.submobjects)
        before = geometry(obj)
        calls = []
        obj.add_updater(lambda mob, dt: calls.append(dt), call=False)
        obj.svg_default.update(fill_color='#0000FF', stroke_color='#008000', stroke_width=4)
        parts = obj.mobjects_from_svg_string(source)
        self.assertEqual(tuple(obj.submobjects), kept)
        self.assertEqual(parts[0].parents, [])
        self.assertFalse(parts[0]._is_bound())
        self.assertEqual(parts[0].get_fill_color().upper(), '#0000FF')
        self.assertEqual(parts[0].get_stroke_color().upper(), '#008000')
        self.assertEqual(obj[0].get_fill_color().upper(), '#FF0000')
        for left, right in zip(before, geometry(obj)):
            np.testing.assert_array_equal(left, right)
        self.assertIsNone(obj.init_svg_mobject())
        self.assertTrue(obj._is_bound())
        self.assertEqual(tuple(obj.submobjects[:len(kept)]), kept)
        self.assertEqual(len(obj.submobjects), len(kept) + 1)
        self.assertEqual(obj[-1].get_fill_color().upper(), '#0000FF')
        self.assertAlmostEqual(obj[-1].get_stroke_width(), 4, places=6)
        self.assertFalse(parts[0]._is_bound())
        scene.wait(.125)
        self.assertTrue(calls)

    def test_invalid_default_mapping_fails_before_the_authored_resolver(self):
        calls = []

        class Resolved(m.SVGMobject):
            def file_name_to_svg_string(self, name):
                calls.append(name)
                return NESTED

        for defaults in ([], (), '', 0, [('color', 'red')], {'unknown': 'red'}, {1: 'red'}):
            with self.subTest(defaults=defaults), self.assertRaises((TypeError, ValueError)):
                Resolved('authored.svg', svg_default=defaults)
            self.assertEqual(calls, [])

    def test_invalid_default_values_respect_resolver_then_assembly_order(self):
        events = []

        class Resolved(m.SVGMobject):
            def file_name_to_svg_string(self, name):
                events.append('resolve')
                return '<svg><rect width="4" height="3"/></svg>'

            def generate_config_style_dict(self):
                events.append('styles')
                return super().generate_config_style_dict()

        with self.assertRaises((TypeError, ValueError)):
            Resolved('authored.svg', svg_default={'fill_color': 'not-a-color'})
        self.assertEqual(events, ['resolve', 'styles'])

    def test_invalid_defaults_leave_live_parts_and_rebuild_receivers_unchanged(self):
        source = '<svg><rect width="4" height="3"/></svg>'
        obj = m.SVGMobject(svg_string=source)
        scene = m.Scene()
        scene.add(obj)
        kept = tuple(obj.submobjects)
        before = geometry(obj)
        for name, value in (('fill_color', 'not-a-color'), ('fill_color', 'x' * 4097),
                            ('stroke_width', -1), ('opacity', float('nan'))):
            old = obj.svg_default[name]
            obj.svg_default[name] = value
            try:
                for action in (lambda: obj.mobjects_from_svg_string(source), obj.init_svg_mobject):
                    with self.subTest(name=name, action=action), self.assertRaises((TypeError, ValueError)):
                        action()
                    self.assertEqual(tuple(obj.submobjects), kept)
                    self.assertTrue(obj._is_bound())
                    for left, right in zip(before, geometry(obj)):
                        np.testing.assert_array_equal(left, right)
            finally:
                obj.svg_default[name] = old

    def test_defaults_copy_and_pickle_preserve_copy_rules_without_latent_admission_state(self):
        source = '<svg><rect width="4" height="3"/></svg>'
        original = m.SVGMobject(svg_string=source, svg_default={'fill_color': '#FF0000'})
        ordinary = m.SVGMobject(svg_string=source)
        self.assertEqual(set(vars(original)), set(vars(ordinary)))
        shallow = original.copy()
        self.assertIs(shallow.svg_default, original.svg_default)
        self.assertIsNot(shallow[0], original[0])
        self.assertFalse(any(name.startswith('_fmn_svg') for name in vars(shallow)))
        before = np.asarray(original[0].get_points()).copy()
        shallow[0].shift(m.RIGHT)
        np.testing.assert_array_equal(original[0].get_points(), before)
        self.assertFalse(np.array_equal(shallow[0].get_points(), before))
        self.assertEqual(shallow.mobjects_from_svg_string(source)[0].get_fill_color().upper(), '#FF0000')

        for clone in (copy.deepcopy(original), pickle.loads(pickle.dumps(original))):
            self.assertEqual(clone.svg_default, original.svg_default)
            self.assertIsNot(clone.svg_default, original.svg_default)
            self.assertFalse(any(name.startswith('_fmn_svg') for name in vars(clone)))
            clone.svg_default['fill_color'] = '#0000FF'
            parts = clone.mobjects_from_svg_string(source)
            self.assertEqual(parts[0].get_fill_color().upper(), '#0000FF')
            self.assertEqual(original[0].get_fill_color().upper(), '#FF0000')
            self.assertEqual(original.svg_default['fill_color'], '#FF0000')

    def test_inherited_svg_factory_keeps_native_strings_and_partial_legacy_recipes_working(self):
        source = '<svg><rect width="4" height="3"/></svg>'
        legacy = importlib.import_module('manimlib.mobject.svg.old_tex_mobject').SingleStringTex
        for obj in (m.Text('source'), m.Tex('x'), legacy('x')):
            with self.subTest(kind=type(obj).__name__):
                before = geometry(obj)
                children = tuple(obj.submobjects)
                previous = dict(getattr(obj, 'svg_default', {}))
                parts = obj.mobjects_from_svg_string(source)
                self.assertEqual(len(parts), 1)
                self.assertFalse(parts[0]._is_bound())
                self.assertEqual(parts[0].parents, [])
                self.assertEqual(tuple(obj.submobjects), children)
                self.assertEqual(dict(getattr(obj, 'svg_default', {})), previous)
                for left, right in zip(before, geometry(obj)):
                    np.testing.assert_array_equal(left, right)
                if isinstance(obj, legacy):
                    self.assertEqual(parts[0].get_fill_color().upper(), '#FFFFFF')

    def test_hole_pixels_are_identical_at_one_four_threads(self):
        class Imported(m.Scene):
            def construct(self):
                self.add(m.SVGMobject(svg_string=NESTED,height=4))
                self.wait(.25)
        class Analytic(m.Scene):
            def construct(self):
                # Explicit reversed inner contour, no SVG parser/boolean used.
                path=m.VMobject().set_points_as_corners([(-2,-2,0),(2,-2,0),(2,2,0),(-2,2,0),(-2,-2,0)])
                inner=m.VMobject().set_points_as_corners([(-1.2,-1.2,0),(-1.2,1.2,0),(1.2,1.2,0),(1.2,-1.2,0),(-1.2,-1.2,0)])
                path.append_vectorized_mobject(inner)
                path.set_fill("#ff0000",1).set_stroke(width=0)
                self.add(path);self.wait(.25)
        outputs=[]
        with tempfile.TemporaryDirectory() as temp:
            for threads in (1,4):
                pair=[]
                for cls in (Imported,Analytic):
                    path=Path(temp)/f'{cls.__name__}-{threads}.y4m'
                    result=cls().render(path,format='y4m',resolution=(128,72),fps=8,threads=threads)
                    self.assertEqual(result.frame_count,2);pair.append(path.read_bytes())
                self.assertEqual(*pair);outputs.append(pair[0])
        self.assertEqual(*outputs)

if __name__=='__main__':unittest.main(verbosity=2)
