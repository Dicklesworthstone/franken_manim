"""Real native SVG paint preparation and publication boundary."""
import unittest
import numpy as np
import manimlib as m

NESTED = '<svg><path fill="red" fill-rule="evenodd" d="M0 0H10V10H0Z M2 2H8V8H2Z"/></svg>'
DASHED = '<svg><path fill="none" stroke="red" stroke-dasharray="2 2" d="M0 0H10"/></svg>'


def build(source, **options):
    mob=m.VMobject()
    specs=m._build_svg_paints(mob,m._native_shell_factory,source,options)
    m._hang_native_children(mob,specs)
    return mob


class NativeSvgPaintTests(unittest.TestCase):
    def test_evenodd_fill_is_not_silently_treated_as_nonzero(self):
        evenodd=build(NESTED);nonzero=build(NESTED.replace('evenodd','nonzero'))
        self.assertFalse(evenodd.looks_identical(nonzero))
        self.assertEqual(len(evenodd),1)
        self.assertEqual(len(evenodd[0]),2)
        self.assertEqual(evenodd[0][0].get_stroke_opacity(),0)

    def test_dash_geometry_follows_native_path_distance(self):
        dashed=build(DASHED)
        self.assertEqual(len(dashed),1)
        self.assertEqual(len(dashed[0]),4)
        for piece,(start,end) in zip(dashed[0].submobjects[1:],[(0,2),(4,6),(8,10)]):
            np.testing.assert_allclose(piece.get_start(),[start,0,0],atol=1e-6)
            np.testing.assert_allclose(piece.get_end(),[end,0,0],atol=1e-6)
            self.assertEqual(piece.get_fill_opacity(),0)

    def test_overrides_do_not_fill_dash_segments(self):
        source=DASHED.replace('fill="none"','fill="blue"').replace('M0 0H10','M0 0H10V10H0Z')
        mob=build(source,fill_opacity=.4,stroke_opacity=.7)
        self.assertAlmostEqual(mob[0][0].get_fill_opacity(),.4,places=6)
        self.assertTrue(all(p.get_fill_opacity()==0 for p in mob[0].submobjects[1:]))
        self.assertTrue(all(abs(p.get_stroke_opacity()-.7)<1e-6 for p in mob[0].submobjects[1:]))

    def test_parse_budget_and_override_failures_do_not_mutate_destination(self):
        mob=m.Square();before=mob.copy();factory_calls=[]
        def factory(*args):
            factory_calls.append(args)
            return m._native_shell_factory(*args)
        for source,options in [('<svg><script/></svg>',{}),(DASHED,{'fill_opacity':float('nan')}),
                               (DASHED,{'stroke_width':-1}), (DASHED,{'unknown':1}),
                               (DASHED.replace('2 2','1e-300 1e-300'),{})]:
            with self.subTest(source=source,options=options),self.assertRaises((ValueError,TypeError)):
                m._build_svg_paints(mob,factory,source,options)
            self.assertTrue(mob.looks_identical(before));self.assertEqual(factory_calls,[])

    def test_solid_legacy_shape_is_unchanged(self):
        source='<svg><rect x="2" y="3" width="4" height="5" fill="red" stroke="blue"/></svg>'
        actual=build(source)
        old=m.VMobject()
        specs=old._build_svg_mobject(m._native_shell_factory,"",source)
        m._hang_native_children(old,specs)
        self.assertTrue(actual.looks_identical(old))

    def test_native_defaults_preserve_paint_alpha_and_authored_opacity(self):
        source = '''<svg opacity="0.5">
          <rect width="2" height="2"/>
          <rect x="3" width="2" height="2" fill-opacity="0.8" stroke-opacity="0.2"/>
        </svg>'''
        defaults = {'fill': 'rgba(255,0,0,0.5)', 'fill-opacity': '0.4',
                    'stroke': 'blue', 'stroke-opacity': '0.6', 'stroke-width': '3'}
        obj = build(source, style_defaults=defaults)
        for part in obj:
            self.assertEqual(part.get_fill_color().upper(), '#FF0000')
            self.assertEqual(part.get_stroke_color().upper(), '#0000FF')
            self.assertAlmostEqual(part.get_stroke_width(), 3, places=6)
        self.assertAlmostEqual(obj[0].get_fill_opacity(), .1, places=6)
        self.assertAlmostEqual(obj[0].get_stroke_opacity(), .3, places=6)
        self.assertAlmostEqual(obj[1].get_fill_opacity(), .2, places=6)
        self.assertAlmostEqual(obj[1].get_stroke_opacity(), .1, places=6)

        overridden = build(source, style_defaults=defaults,
                           fill_opacity=.9, stroke_opacity=.7, stroke_width=5)
        for part in overridden:
            self.assertAlmostEqual(part.get_fill_opacity(), .9, places=6)
            self.assertAlmostEqual(part.get_stroke_opacity(), .7, places=6)
            self.assertAlmostEqual(part.get_stroke_width(), 5, places=6)

    def test_native_defaults_survive_size_refinement_and_paint_layer_lowering(self):
        source = '<svg viewBox="0 0 16 16"><path d="M0 0C16 0 0 16 16 16"/></svg>'
        defaults = {'fill': 'red', 'fill-opacity': '0.4', 'stroke': 'blue',
                    'stroke-opacity': '0.6', 'stroke-width': '3'}
        ordinary = build(source, style_defaults=defaults)
        sized = build(source, style_defaults=defaults, height=4, width=None)
        self.assertGreater(len(sized[0].get_points()), len(ordinary[0].get_points()))
        self.assertEqual(sized[0].get_fill_color().upper(), '#FF0000')
        self.assertAlmostEqual(sized[0].get_fill_opacity(), .4, places=6)
        self.assertEqual(sized[0].get_stroke_color().upper(), '#0000FF')
        self.assertAlmostEqual(sized[0].get_stroke_opacity(), .6, places=6)
        self.assertAlmostEqual(sized[0].get_stroke_width(), 3, places=6)

        split_source = '''<svg><path fill-rule="evenodd" stroke-dasharray="2 2"
          d="M0 0H10V10H0Z M2 2H8V8H2Z"/></svg>'''
        split = build(split_source, style_defaults=defaults)
        fill, *strokes = split[0].submobjects
        self.assertEqual(fill.get_fill_color().upper(), '#FF0000')
        self.assertEqual(fill.get_stroke_opacity(), 0)
        self.assertGreater(len(strokes), 1)
        for stroke in strokes:
            self.assertEqual(stroke.get_fill_opacity(), 0)
            self.assertEqual(stroke.get_stroke_color().upper(), '#0000FF')
            self.assertAlmostEqual(stroke.get_stroke_opacity(), .6, places=6)

    def test_native_default_validation_precedes_factory_calls_and_destination_changes(self):
        source = '<svg><rect width="4" height="3"/></svg>'
        mob = m.Square()
        before = mob.copy()
        before_fields = set(vars(mob))
        factory_calls = []
        string_calls = []

        def factory(*args):
            factory_calls.append(args)
            return m._native_shell_factory(*args)

        class MustNotStringify:
            def __str__(self):
                string_calls.append('str')
                return 'red'

        invalid_defaults = [
            None, [], [('fill', 'red')],
            {'fill': MustNotStringify()}, {'fill': 12}, {1: 'red'},
            {'color': 'red'}, {'opacity': '0.5'},
            {'fill': 'not-a-color'}, {'fill-opacity': 'NaN'},
            {'stroke-opacity': 'inf'}, {'stroke-width': '-1'},
            {'stroke-width': '1e308in'},
            {'fill': 'url(https://example.invalid/paint)'},
            {'fill': 'url(#missing)'},
            {'fill': 'x' * 4097},
            {'fill': 'red', 'fill-opacity': '1', 'stroke': 'blue',
             'stroke-opacity': '1', 'stroke-width': '2', 'extra': 'red'},
        ]
        for defaults in invalid_defaults:
            with self.subTest(defaults=defaults), self.assertRaises((ValueError, TypeError)):
                m._build_svg_paints(mob, factory, source, {'style_defaults': defaults})
            self.assertTrue(mob.looks_identical(before))
            self.assertEqual(set(vars(mob)), before_fields)
            self.assertEqual(factory_calls, [])
            self.assertEqual(string_calls, [])

    def test_default_byte_budget_counts_utf8_and_keeps_the_document_budget_independent(self):
        source = '<svg><rect width="4" height="3"/></svg>'
        for padding in (' ' * 4089, '\u2003' * 1363):
            value = padding + 'red'
            self.assertEqual(len('fill'.encode()) + len(value.encode()), 4096)
            obj = build(source, style_defaults={'fill': value})
            self.assertEqual(obj[0].get_fill_color().upper(), '#FF0000')
            mob = m.Square()
            before = mob.copy()
            calls = []

            def factory(*args):
                calls.append(args)
                return m._native_shell_factory(*args)

            with self.assertRaises((ValueError, TypeError)):
                m._build_svg_paints(mob, factory, source, {'style_defaults': {'fill': ' ' + value}})
            self.assertTrue(mob.looks_identical(before))
            self.assertEqual(calls, [])

        # Both budgets are independent. A document exactly at its byte limit
        # still accepts maximum-size defaults; XML rewriting would exceed it.
        prefix = '<svg><rect width="4" height="3"/>'
        suffix = '</svg>'
        maximum_source = prefix + ' ' * (1_048_576 - len(prefix) - len(suffix)) + suffix
        obj = build(maximum_source, style_defaults={'fill': ' ' * 4089 + 'red'})
        self.assertEqual(obj[0].get_fill_color().upper(), '#FF0000')
        mob = m.Square()
        before = mob.copy()
        calls = []

        def factory(*args):
            calls.append(args)
            return m._native_shell_factory(*args)

        with self.assertRaises(ValueError):
            m._build_svg_paints(mob, factory, maximum_source + ' ', {'style_defaults': {'fill': 'red'}})
        self.assertTrue(mob.looks_identical(before))
        self.assertEqual(calls, [])

    def test_empty_native_defaults_match_the_existing_import_path(self):
        source = '<svg><rect width="4" height="3" fill="red" stroke="blue"/></svg>'
        self.assertTrue(build(source).looks_identical(build(source, style_defaults={})))

if __name__=='__main__':unittest.main(verbosity=2)
