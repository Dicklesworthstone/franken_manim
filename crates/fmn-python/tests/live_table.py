"""Real-native reflow, retained ownership and data-animation witnesses."""
from __future__ import annotations
import copy
from pathlib import Path
import pickle
import tempfile
import unittest

import numpy as np
import manimlib as m
from fmn_python.table import TableMobject, TableDataAnimation


def points(obj):
    return [np.asarray(member.get_points()).copy() for member in obj.family_members_with_points()]


def equal_geometry(case, actual, expected):
    left, right = points(actual), points(expected)
    case.assertEqual(len(left), len(right))
    for a, b in zip(left, right):
        np.testing.assert_allclose(a, b, atol=4e-6)


class LiveTableTests(unittest.TestCase):
    def table(self):
        return TableMobject(['name', 'value'], [['a', '1'], ['b', '2']], font_size=36)

    def test_reflow_retains_cells_rules_updaters_annotations_and_clock(self):
        table=self.table();scene=m.Scene();scene.add(table)
        cell=table.get_cell(0,1);rule=table.get_rules()[0]
        cell.set_color(m.RED);rule.set_stroke(m.GREEN,7)
        note=m.Dot(cell.get_center()+m.UP*.2,radius=.02);cell.add(note)
        seen=[];cell.add_updater(lambda obj,dt:seen.append(dt),call=False)
        anchor=cell._table_anchor.get_center().copy();relative=note.get_center()-anchor
        upper=table._table_anchors[2].get_center().copy()
        root_note=m.Dot((3,2,0));table.add(root_note)
        table.set_cell(0,'value','12345')
        self.assertIs(table.get_cell(0,1),cell);self.assertIs(table.get_rules()[0],rule)
        self.assertIs(cell.submobjects[-1],note);self.assertIs(table.submobjects[-1],root_note)
        self.assertEqual(cell._table_content[0].get_color(),m.RED)
        self.assertEqual(rule.get_stroke_color(),m.GREEN)
        np.testing.assert_allclose(table._table_anchors[2].get_center(),upper,atol=2e-6)
        np.testing.assert_allclose(note.get_center()-cell._table_anchor.get_center(),relative,atol=2e-6)
        self.assertEqual(seen,[]);self.assertEqual(scene.get_time(),0)
        scene.wait(.125);self.assertTrue(seen)

    def test_live_csv_replacement_preserves_native_scalar_rules(self):
        table=self.table();cell=table.get_cell(0,1)
        table.set_csv('name;value\na;3.5\nb;\n',separator=';')
        self.assertEqual(table.values,(('a','3.5'),('b','')))
        self.assertIs(table.get_cell(0,1),cell)

    def test_grid_shape_edits_keep_positional_survivors_and_drop_removed_cells(self):
        table=self.table();old=table.get_cell(1,0);header=table.get_headers()[1]
        table.set_data([['a','1','x'],['b','2','y'],['c','3','z']],headers=['name','value','extra'])
        self.assertEqual(table.shape,(3,3));self.assertIs(table.get_cell(1,0),old)
        self.assertIs(table.get_headers()[1],header)
        self.assertEqual(len(table.get_rules()),6)
        table.set_data([['only']],headers=['one'])
        self.assertEqual(table.shape,(1,1));self.assertNotIn(old,table.get_family())
        self.assertEqual(len(table.get_rules()),2)

    def test_empty_cells_have_native_rule_centers_and_can_gain_or_lose_glyphs(self):
        table=TableMobject(['a','b'],[['',''],['','']])
        cell=table.get_cell(0,0);center=cell.get_center().copy()
        self.assertGreater(np.linalg.norm(center),.01)
        self.assertEqual(len(cell._table_content),0)
        table.set_cell(0,0,'abc');self.assertEqual(len(cell._table_content),3)
        table.set_cell(0,0,'');self.assertEqual(len(cell._table_content),0)
        self.assertIs(cell,table.get_cell(0,0))
        np.testing.assert_allclose(cell.get_center(),center,atol=2e-6)

    def test_reflow_commutes_with_shear_reflection_rotation_and_translation(self):
        # Independent path: native reflow while axis-aligned, THEN the authored
        # affine map. Compare to reflow performed on already placed geometry.
        transform=np.array([[-1,.4,.2],[.3,1.2,-.1],[.25,.5,1]])
        shift=np.array([2,-1,.5])
        actual=self.table();expected=self.table()
        actual.apply_matrix(transform,about_point=m.ORIGIN).shift(shift)
        actual.set_data([['wide column','10'],['z','']])
        expected.set_data([['wide column','10'],['z','']])
        expected.apply_matrix(transform,about_point=m.ORIGIN).shift(shift)
        equal_geometry(self,actual,expected)

    def test_refusals_preserve_geometry_and_allow_recovery(self):
        table=self.table();before=points(table);values=table.values
        for rows in ([['a']], [['x','数'],['y','2']], [['ok',1],['b','2']]):
            with self.assertRaises((ValueError,TypeError)):
                table.set_data(rows)
            self.assertEqual(table.values,values)
            for a,b in zip(points(table),before):np.testing.assert_array_equal(a,b)
        table.set_cell(0,0,'ready');self.assertEqual(table.values[0][0],'ready')

    def test_input_callback_edits_are_not_overwritten_and_reentry_is_refused(self):
        table=self.table()
        def edited():
            table.get_cell(0,0).shift((3,0,0))
            yield ['new','4'];yield ['b','2']
        with self.assertRaisesRegex(RuntimeError,'changed'):
            table.set_data(edited())
        self.assertEqual(table.values[0][0],'a')
        edited_center=table.get_cell(0,0).get_center().copy()
        def nested():
            table.set_cell(1,0,'nested')
            yield ['new','4'];yield ['b','2']
        with self.assertRaisesRegex(RuntimeError,'reenter'):
            table.set_data(nested())
        np.testing.assert_array_equal(table.get_cell(0,0).get_center(),edited_center)
        table.set_cell(0,0,'recovered')

    def test_callback_copies_and_checkpoints_remain_editable(self):
        table=self.table();scene=m.Scene();scene.add(table);saved=[]
        def rows():
            saved.extend((table.copy(),copy.deepcopy(table),pickle.loads(pickle.dumps(table))))
            saved.append(scene.get_state())
            yield ['new','10'];yield ['b','2']
        table.set_data(rows())
        for clone in saved[:3]:
            clone.set_cell(0,0,'clone')
            self.assertEqual(clone.values[0][0],'clone')
            self.assertIsNot(clone.get_cell(0,0),table.get_cell(0,0))
        scene.restore_state(saved[3]);table.set_cell(0,0,'restored')
        self.assertEqual(table.values[0][0],'restored')

    def test_equal_data_is_a_true_noop_and_degenerate_chart_refuses(self):
        table=self.table();glyph=table.get_cell(0,0)._table_content[0]
        view=glyph.get_points();table.set_data(table.values)
        self.assertIs(glyph,table.get_cell(0,0)._table_content[0]);np.testing.assert_array_equal(view,glyph.get_points())
        table.stretch(0,0)
        with self.assertRaisesRegex(ValueError,'nondegenerate'):
            table.set_cell(0,0,'new')

    def test_data_animation_uses_transform_path_rate_lag_and_exact_endpoint(self):
        table=self.table();cell=table.get_cell(0,1)
        anim=table.animate_data([['large','42'],['b','']],rate_func=m.linear,path_arc=.6,lag_ratio=.01)
        self.assertIsInstance(anim,TableDataAnimation);self.assertTrue(m._requires_python_animation(anim))
        anim.begin();start=points(table);anim.interpolate(.5)
        self.assertTrue(any(not np.array_equal(a,b) for a,b in zip(start,points(table))))
        self.assertEqual(table.values,(('a','1'),('b','2')))
        anim.finish()
        self.assertEqual(table.values,(('large','42'),('b','')))
        self.assertIs(cell,table.get_cell(0,1))
        self.assertEqual(len(table.get_cell(1,1)._table_content),0)
        self.assertFalse(vars(table).get('_is_animating',False))
        table.set_cell(0,0,'again')

    def test_returning_rate_and_cancel_restore_committed_table(self):
        table=self.table();initial=table.copy()
        anim=table.animate_data([['abc','100'],['d','3']],rate_func=m.there_and_back)
        anim.begin();anim.interpolate(.5);anim.finish()
        self.assertEqual(table.values,initial.values);equal_geometry(self,table,initial)
        anim=table.animate_data([['abc','100'],['d','3']],rate_func=m.linear)
        anim.begin();anim.interpolate(.4);anim.abort()
        self.assertEqual(table.values,initial.values);equal_geometry(self,table,initial)
        table.set_cell(0,1,'20')

    def test_partial_final_endpoint_is_not_published_as_completed_data(self):
        table=self.table();initial=table.values
        anim=table.animate_data([['abc','100'],['d','3']],rate_func=m.linear,final_alpha_value=.5)
        anim.begin();anim.finish()
        self.assertEqual(table.values,initial)
        with self.assertRaisesRegex(RuntimeError,'unfinished'):
            table.set_cell(0,0,'other')
        anim.final_alpha_value=1;anim.finish()
        self.assertEqual(table.values,(('abc','100'),('d','3')))
        table.set_cell(0,0,'other')

    def test_succession_resolves_targets_at_begin_and_preserves_cell_handles(self):
        table=self.table();scene=m.Scene();scene.add(table);cell=table.get_cell(0,0)
        first=table.animate_data([['first','10'],['b','2']],rate_func=m.linear)
        second=table.animate_data([['last','20'],['b','2']],rate_func=m.linear)
        scene.play(m.Succession(first,second),run_time=.5)
        self.assertEqual(table.values[0][0],'last');self.assertIs(table.get_cell(0,0),cell)
        self.assertGreater(scene.get_time(),0)
        with self.assertRaises(ValueError):table.animate_data([['only']],headers=['a'])
        with self.assertRaises(m._CapabilityError):table.animate.set_cell(0,0,'x')

    def test_value_tracker_can_drive_discrete_live_table_updates(self):
        table=self.table();scene=m.Scene();tracker=m.ValueTracker(0);scene.add(table)
        table.add_updater(lambda obj:obj.set_cell(0,1,str(round(tracker.get_value()))),call=False)
        scene.play(tracker.animate.set_value(8),run_time=.25,rate_func=m.linear)
        self.assertEqual(table.values[0][1],'8')

    def test_row_sort_moves_original_cells_to_native_sorted_layout(self):
        rows = [('tall\nlabel', '10'), ('foo', '2'), ('bar', '2')]
        sorted_rows = [rows[1], rows[2], rows[0]]
        table = TableMobject(['name', 'n'], rows)
        expected = TableMobject(['name', 'n'], sorted_rows)
        for obj in (table, expected):
            obj.stretch(1.6, 0).rotate(.4, axis=m.RIGHT).shift(m.UP)
        scene = m.Scene().add(table)
        cells = [table.get_cell(r, 'name') for r in range(3)]
        glyph = cells[0]._table_content[0]
        glyph.set_color(m.RED)
        note = m.Dot(cells[0]._table_anchor.get_center() + .3*m.LEFT, radius=.02)
        cells[0].add(note)
        before = note.get_center() - cells[0]._table_anchor.get_center()
        seen = []
        def tick(obj, dt): seen.append(dt)
        cells[0].add_updater(tick, call=False)
        rule = table.get_rules()[2]
        points_view = glyph.get_points()
        self.assertIs(table.sort_rows('n', key=int), table)
        self.assertEqual(table.values, tuple(sorted_rows))
        self.assertEqual([table.get_cell(i, 0) for i in range(3)], [cells[1], cells[2], cells[0]])
        self.assertIs(table.get_cell(2, 0)._table_content[0], glyph)
        self.assertIs(table.get_rules()[2], rule)
        self.assertEqual(glyph.get_color(), m.RED)
        self.assertIn(tick, cells[0].updaters)
        self.assertIs(cells[0].submobjects[-1], note)
        np.testing.assert_allclose(points_view, glyph.get_points(), atol=2e-6)
        np.testing.assert_allclose(note.get_center() - cells[0]._table_anchor.get_center(), before, atol=2e-6)
        # A separate table laid out directly from sorted text checks row heights,
        # horizontal rules, and centers after a 3D affine transform.
        equal_geometry(self, table.get_rules(), expected.get_rules())
        for i in range(3):
            equal_geometry(self, table.get_cell(i, 0)._table_content, expected.get_cell(i, 0)._table_content)
        self.assertEqual(scene.get_time(), 0)

    def test_row_sort_animation_moves_rows_before_committing_metadata(self):
        table = self.table()
        other = table.copy().sort_rows('value', reverse=True)
        cell = table.get_cell(0, 0)
        original = table.values
        start = cell._table_anchor.get_center().copy()
        end = other.get_cell(1, 0)._table_anchor.get_center().copy()
        animation = table.animate_sort_rows('value', reverse=True, rate_func=m.linear)
        animation.begin()
        animation.interpolate(.5)
        self.assertEqual(table.values, original)
        self.assertIs(table.get_cell(0, 0), cell)
        np.testing.assert_allclose(cell._table_anchor.get_center(), .5 * (start + end), atol=2e-6)
        animation.finish()
        self.assertIs(table.get_cell(1, 0), cell)
        self.assertEqual(table.values, other.values)
        equal_geometry(self, table, other)
        # The shorthand is a semantic row move, including when played in a scene.
        scene = m.Scene().add(table)
        scene.play(table.animate.sort_rows('name'), run_time=.125)
        self.assertEqual(table.values, original)
        self.assertIs(table.get_cell(0, 0), cell)

    def test_partial_returning_aborted_and_deferred_sorts(self):
        table = self.table()
        original = table.copy()
        cell = table.get_cell(0, 0)
        animation = table.animate_sort_rows('name', reverse=True, rate_func=m.linear,
                                            final_alpha_value=.5)
        animation.begin()
        animation.finish()
        self.assertEqual(table.values, original.values)
        with self.assertRaisesRegex(RuntimeError, 'unfinished'):
            table.set_cell(0, 0, 'new')
        animation.abort()
        equal_geometry(self, table, original)
        self.assertIs(table.get_cell(0, 0), cell)
        returning = table.animate_sort_rows('name', reverse=True, rate_func=m.there_and_back)
        returning.begin()
        returning.interpolate(.5)
        returning.finish()
        equal_geometry(self, table, original)
        self.assertEqual(table.values, original.values)
        # Earlier data edits in the same scene can change the desired order.
        pending = table.animate_sort_rows('value', key=int, rate_func=m.linear)
        table.set_cell(0, 'value', '20')
        scene = m.Scene().add(table)
        scene.play(pending, run_time=.125)
        self.assertEqual(table.values, (('b', '2'), ('a', '20')))
        self.assertIs(table.get_cell(1, 0), cell)

    def test_sort_key_errors_preserve_scene_and_reentry_is_retryable(self):
        table = self.table()
        cells = tuple(table._table_cells)
        called = []
        def key(value):
            called.append(value)
            if value == '2':
                table.set_cell(0, 0, 'replace')
            return value
        with self.assertRaisesRegex(RuntimeError, 'reenter'):
            table.sort_rows('value', key=key)
        self.assertEqual(called, ['1', '2'])
        self.assertEqual(table.values, (('a', '1'), ('b', '2')))
        self.assertEqual(tuple(table._table_cells), cells)
        def recolor(value):
            table.get_cell(0, 0).set_color(m.RED)
            return value
        with self.assertRaisesRegex(RuntimeError, 'changed'):
            table.sort_rows(0, key=recolor, reverse=True)
        self.assertEqual(table.get_cell(0, 0)._table_content[0].get_color(), m.RED)
        table.sort_rows(-1, reverse=True)
        self.assertEqual(table.values[0][0], 'b')

    def test_sort_rejects_conflicting_shared_rows_and_restores_path_failures(self):
        table = self.table()
        first, second = table.get_cell(0, 0), table.get_cell(1, 0)
        note = m.Dot()
        first.add(note)
        second.add(note)
        scene = m.Scene().add(table)
        before = note.get_center().copy()
        with self.assertRaisesRegex(ValueError, 'conflicting'):
            table.sort_rows('name', reverse=True)
        np.testing.assert_array_equal(note.get_center(), before)
        self.assertIs(table.get_cell(0, 0), first)
        second.remove(note)
        expected = table.copy()
        error = RuntimeError("path failed")
        def path(start, end, alpha):
            if .5 < alpha < 1:
                raise error
            return start + alpha * (end - start)
        animation = table.animate_sort_rows('name', reverse=True, path_func=path, rate_func=m.linear)
        animation.begin()
        animation.interpolate(.4)
        with self.assertRaises(RuntimeError) as caught:
            animation.interpolate(.6)
        self.assertIs(caught.exception, error)
        self.assertEqual(table.values, expected.values)
        equal_geometry(self, table, expected)
        self.assertIs(table.get_cell(0, 0), first)
        scene.play(table.animate.sort_rows('name', reverse=True), run_time=.125)
        self.assertIs(table.get_cell(1, 0), first)

    def test_sort_scene_replacement_carries_the_displayed_dataset(self):
        table = self.table()
        scene = m.Scene().add(table)
        animation = table.animate_sort_rows('name', reverse=True, rate_func=m.linear)
        animation.replace_mobject_with_target_in_scene = True
        scene.play(animation, run_time=.125)
        self.assertNotIn(table, scene.mobjects)
        result = animation.target_mobject
        self.assertIn(result, scene.mobjects)
        self.assertEqual(result.values, (('b', '2'), ('a', '1')))
        equal_geometry(self, result, table)

    def test_saved_table_restores_exact_shape_dataset_and_render_repeatedly(self):
        for bound in (False, True):
            with self.subTest(bound=bound):
                table = self.table()
                table.rotate(.2).stretch(1.3, 0)
                table.note = m.Dot((1, .3, 0), radius=.08)
                table.add(table.note)
                table.get_cell(0, 0).set_color(m.RED)
                scene = m.Scene()
                parent = m.VGroup(table)
                if bound:
                    scene.add(parent)
                roots = tuple(scene.mobjects)
                table.save_state()
                saved = table.saved_state
                saved_cells = tuple(saved._table_cells)
                camera = m.Camera(resolution=(128, 72))
                expected_frame = camera.capture_snapshot(saved).png()
                for headers, rows in ((['X'], [['much longer']]),
                                      (['X', 'Y', 'Z'], [['q', '', 'r']] * 3)):
                    table.set_data(rows, headers=headers).shift(m.UP)
                    self.assertIs(table.restore(), table)
                    self.assertIs(table.saved_state, saved)
                    self.assertIs(parent[0], table)
                    self.assertEqual(tuple(scene.mobjects), roots)
                    self.assertEqual(table.headers, saved.headers)
                    self.assertEqual(table.values, saved.values)
                    self.assertEqual(table.shape, saved.shape)
                    self.assertIs(table.note, table.submobjects[-1])
                    self.assertIsNot(table.note, saved.note)
                    self.assertTrue(set(map(id, table.get_family())).isdisjoint(map(id, saved.get_family())))
                    self.assertEqual(tuple(saved._table_cells), saved_cells)
                    self.assertEqual(camera.capture_snapshot(table).png(), expected_frame)
                    equal_geometry(self, table, saved)
                    table.get_cell(0, 0).set_color(m.GREEN)
                    self.assertEqual(saved.get_cell(0, 0)._table_content[0].get_color(), m.RED)
                self.assertEqual(scene.get_time(), 0)

    def test_saved_table_recovers_partial_morphs_and_stale_animations_cannot_republish(self):
        for kind in ('row sort', 'data'):
            with self.subTest(kind=kind):
                table = self.table().save_state()
                table.set_data([['x', '10'], ['y', '22']])
                if kind == 'row sort':
                    anim = table.animate_sort_rows(1, reverse=True, rate_func=m.linear, final_alpha_value=.5)
                else:
                    anim = table.animate_data([['A', '0'], ['B', '3']], rate_func=m.linear, final_alpha_value=.5)
                anim.begin()
                with self.assertRaisesRegex(RuntimeError, 'active'):
                    table.restore()
                anim.finish()
                table.restore()
                self.assertEqual(table.values, table.saved_state.values)
                equal_geometry(self, table, table.saved_state)
                with self.assertRaisesRegex(RuntimeError, 'restored'):
                    anim.finish()
                anim.abort()
                table.set_cell(0, 'value', '55')
                self.assertEqual(table.values[0], ('a', '55'))

    def test_restore_copies_foreign_table_and_keeps_original_after_failed_publication(self):
        source = self.table()
        foreign_scene = m.Scene().add(source)
        table = TableMobject(['only'], [['x']])
        scene = m.Scene().add(table)
        roots, foreign_roots = tuple(scene.mobjects), tuple(foreign_scene.mobjects)
        table.saved_state = source
        old_cells = tuple(table._table_cells)
        old_values = table.values
        old_record = points(table)
        original_set = table.set_submobjects
        error = RuntimeError('setter raised after replacing the family')
        def fail_once(children):
            del table.set_submobjects
            original_set(children)
            raise error
        table.set_submobjects = fail_once
        with self.assertRaises(RuntimeError) as caught:
            table.restore()
        self.assertIs(caught.exception, error)
        self.assertEqual(table.values, old_values)
        self.assertEqual(tuple(table._table_cells), old_cells)
        for left, right in zip(points(table), old_record, strict=True):
            np.testing.assert_array_equal(left, right)
        table.restore()
        equal_geometry(self, table, source)
        self.assertEqual(table.values, source.values)
        self.assertIs(source._scene, foreign_scene)
        self.assertIs(table._scene, scene)
        self.assertEqual(tuple(scene.mobjects), roots)
        self.assertEqual(tuple(foreign_scene.mobjects), foreign_roots)

    def test_scene_and_builder_restore_captured_dataset_across_grid_shapes(self):
        camera = m.Camera(resolution=(128, 72))
        for builder, headers, rows in (
                (False, ['only'], [['LONG SOURCE']]),
                (True, ['A', 'B', 'C'], [['x', '', 'z']] * 3)):
            with self.subTest(builder=builder):
                table = self.table()
                scene = m.Scene().add(table)
                table.save_state()
                saved = table.saved_state
                table.set_data(rows, headers=headers).shift(m.RIGHT)
                table.add(m.Dot(m.DOWN))
                animation = (table.animate(run_time=.125).restore() if builder
                             else m.Restore(mobject=table, path_arc=.4, run_time=.125))
                # Keep the selected saved object live up to begin, even when
                # the author saves another checkpoint after construction.
                table.save_state()
                saved.set_cell(0, 0, 'captured').set_color(m.RED)
                expected = camera.capture_snapshot(saved).png()
                scene.play(animation)
                self.assertEqual(table.headers, saved.headers)
                self.assertEqual(table.values, saved.values)
                self.assertEqual(table.shape, saved.shape)
                self.assertEqual(table.saved_state.headers, tuple(headers))
                self.assertEqual(camera.capture_snapshot(table).png(), expected)
                self.assertEqual(tuple(scene.mobjects), (table,))
                self.assertGreaterEqual(scene.get_time(), .125)
                self.assertIsNot(table.get_cell(0, 0), saved.get_cell(0, 0))
                table.set_cell(0, 0, 'next')

    def test_animated_restore_partial_keeps_live_source_selectors_and_recovers(self):
        table = self.table()
        camera = m.Camera(resolution=(128, 72))
        scene = m.Scene().add(table)
        table.save_state()
        saved = table.saved_state
        expected = camera.capture_snapshot(saved).png()
        table.set_data([['x'], ['y'], ['z']], headers=['new']).shift(m.RIGHT)
        original, cells = table.values, tuple(table.get_cell(i, 0) for i in range(3))
        before = camera.capture_snapshot(table).png()
        rules = tuple(table.get_rules())
        animation = m.Restore(table, final_alpha_value=.5, rate_func=m.linear, lag_ratio=.01)
        animation.begin()
        animation.interpolate(.4)
        self.assertEqual(tuple(table.get_cell(i, 0) for i in range(3)), cells)
        self.assertEqual(tuple(table.get_rules()), rules)
        animation.finish()
        self.assertEqual(table.values, original)
        partial_frame = camera.capture_snapshot(table).png()
        self.assertNotIn(partial_frame, (before, expected))
        with self.assertRaisesRegex(RuntimeError, 'unfinished'):
            table.set_cell(0, 0, 'stale')
        copied = table.copy()
        copied._structure()
        self.assertTrue(all(copied.get_cell(i, 0) is not cells[i] for i in range(3)))
        table.save_state()
        partial = table.saved_state
        table.saved_state = saved
        table.restore()
        with self.assertRaisesRegex(RuntimeError, 'restored'):
            animation.finish()
        animation.abort()
        self.assertEqual(camera.capture_snapshot(table).png(), expected)
        table.saved_state = partial
        table.restore()
        self.assertEqual(table.values, original)
        self.assertEqual(camera.capture_snapshot(table).png(), partial_frame)
        self.assertTrue(all(table.get_cell(i, 0) in table.get_family() for i in range(3)))
        table.saved_state = saved
        table.restore()
        self.assertEqual(tuple(scene.mobjects), (table,))

    def test_returning_and_failed_restore_preserve_original_handles_and_pixels(self):
        table = self.table()
        scene = m.Scene().add(table)
        table.save_state()
        table.set_data([['different']], headers=['one']).shift(m.RIGHT)
        cell = table.get_cell(0, 0)
        glyph = cell._table_content[0]
        camera = m.Camera(resolution=(128, 72))
        before = camera.capture_snapshot(table).png()
        scene.play(m.Restore(table, rate_func=m.there_and_back), run_time=.125)
        self.assertIs(table.get_cell(0, 0), cell)
        self.assertIs(cell._table_content[0], glyph)
        self.assertEqual(camera.capture_snapshot(table).png(), before)
        failure = RuntimeError('authored table path failed')
        def path(a, b, alpha):
            if .5 < alpha < 1:
                raise failure
            return a + alpha * (b - a)
        animation = m.Restore(table, rate_func=m.linear, path_func=path)
        animation.begin()
        animation.interpolate(.4)
        self.assertNotEqual(camera.capture_snapshot(table).png(), before)
        with self.assertRaises(RuntimeError) as caught:
            animation.interpolate(.7)
        self.assertIs(caught.exception, failure)
        self.assertEqual(table.values, (('different',),))
        self.assertIs(table.get_cell(0, 0), cell)
        self.assertIs(cell._table_content[0], glyph)
        self.assertEqual(camera.capture_snapshot(table).png(), before)
        animation.abort()
        table.set_cell(0, 0, 'editable')

    def test_native_table_render_matches_raw_native_grid_at_one_four_threads(self):
        class Actual(m.Scene):
            def construct(self):
                table=TableMobject(['x'],[['1']],font_size=48)
                self.add(table);self.wait(.25)
        class Expected(m.Scene):
            def construct(self):
                raw=m.VMobject();specs=m._build_table(raw,m._native_shell_factory,['x'],[['1']])
                m._hang_native_children(raw,specs)
                raw[0].set_stroke(m.GREY_B);raw[1].set_stroke(m.GREY_B)
                raw[2].set_color(m.BLUE_B);raw[3].set_color(m.WHITE)
                raw.shift(-raw[0].get_center());self.add(raw);self.wait(.25)
        with tempfile.TemporaryDirectory() as directory:
            outputs=[]
            for threads in (1,4):
                pair=[]
                for cls in (Actual,Expected):
                    path=Path(directory)/f'{cls.__name__}-{threads}.y4m'
                    receipt=cls().render(path,format='y4m',resolution=(96,54),fps=8,threads=threads)
                    self.assertEqual(receipt.frame_count,2);pair.append(path.read_bytes())
                self.assertEqual(*pair);outputs.append(pair[0])
            self.assertEqual(*outputs)

if __name__=='__main__':unittest.main(verbosity=2)
