"""Full native scene witnesses for the enhanced network front door."""
from __future__ import annotations
import copy
import io
import itertools
from pathlib import Path
import pickle
import tempfile
import unittest

import numpy as np
import manimlib as m
from fmn_python.network_graph import (
    FlowAlongEdges, NetworkGraph, NetworkLayoutAnimation, TraverseGraph,
)


class NetworkSceneTests(unittest.TestCase):
    def graph(self, labels=False):
        return NetworkGraph(['a','b','c'], [('a','b'),('b','c')], layout='circular',
                            layout_scale=1, labels=labels)

    def connected(self, graph):
        for (a,b), edge in graph.edges.items():
            if a != b:
                np.testing.assert_allclose(edge.get_start(),graph.vertices[a].get_center(),atol=2e-6)
                np.testing.assert_allclose(edge.get_end(),graph.vertices[b].get_center(),atol=2e-6)
            else:
                np.testing.assert_allclose(edge[0].get_center(),graph.vertices[a].get_center(),atol=2e-6)
        for name,label in graph.labels.items():
            np.testing.assert_allclose(label.get_center(),graph.vertices[name].get_center(),atol=2e-6)

    def test_native_circular_layout_and_painter_order(self):
        graph=self.graph(True)
        self.assertEqual(graph.node_names,('a','b','c'))
        self.assertEqual(graph.edge_pairs,(('a','b'),('b','c')))
        for i,node in enumerate(graph.vertices.values()):
            angle=2*np.pi*i/3
            np.testing.assert_allclose(node.get_center(),(np.cos(angle),np.sin(angle),0),atol=2e-6)
        self.assertIs(graph[0][0],graph.get_edge('a','b'))
        self.assertIs(graph.get_edge('b','a'),graph.get_edge('a','b'))
        self.connected(graph)

    def test_inferred_nodes_duplicates_and_self_loops(self):
        graph=NetworkGraph(edges=[('b','a'),('a','b'),('a','a')],layout='circular')
        self.assertEqual(graph.node_names,('b','a'))
        self.assertEqual(len(graph.edges),2)
        graph.vertices['a'].shift((2,1,3));graph.refresh_edges()
        self.connected(graph)
        self.assertGreater(graph.get_edge('a','a').get_arc_length(),.1)

    def test_layouts_are_the_native_algorithms_not_host_reimplementations(self):
        graph=self.graph()
        for kind,options in [('spring',{'seed':13}),('shell',{'shells':[['b','c'],['a']]}),
                             ('breadth_first',{'root':'a'})]:
            names,_,positions=m._network_graph_layout(list(graph.node_names),list(graph.edge_pairs),kind,**options)
            graph.change_layout(kind,layout_scale=3,center=(1,2,3),**options)
            for name,p in zip(names,positions):
                np.testing.assert_allclose(graph.vertices[name].get_center(),3*np.array(p)+(1,2,3),atol=3e-6)
            self.connected(graph)

    def test_disconnected_breadth_first_keeps_every_vertex(self):
        graph=NetworkGraph(['a','b','c'],[('a','b')],layout='breadth_first',layout_scale=1,
                           layout_config={'root':'a'})
        np.testing.assert_allclose(graph.vertices['c'].get_center(),(1.5,0,0),atol=2e-6)
        self.connected(graph)

    def test_custom_layout_2d_3d_and_detached_readback(self):
        graph=self.graph()
        graph.change_layout({'a':(0,1),'b':(1,0,2),'c':(-1,0)},layout_scale=1)
        values=graph.get_layout();values['a'][:]=50
        np.testing.assert_allclose(graph.vertices['a'].get_center(),(0,1,0),atol=2e-6)
        graph.set_vertex_positions({'a':(2,3,4)})
        self.connected(graph)

    def test_update_preserves_styles_identities_views_annotations_and_time(self):
        graph=self.graph(True);scene=m.Scene();scene.add(graph)
        edge=graph.get_edge('a','b');view=edge.get_points()
        edge.set_stroke(m.RED,7);note=m.Square(.2);edge.add(note)
        seen=[];graph.vertices['a'].add_updater(lambda obj,dt:seen.append(dt),call=False)
        before=tuple(graph.vertices.values()),tuple(graph.edges.values())
        graph.change_layout('spring',seed=7)
        self.assertEqual(before,(tuple(graph.vertices.values()),tuple(graph.edges.values())))
        self.assertIs(edge[0],note);self.assertEqual(edge.get_stroke_color(),m.RED)
        np.testing.assert_allclose(view,edge.get_points())
        self.assertEqual(seen,[]);self.assertEqual(scene.get_time(),0)
        self.connected(graph)

    def test_individual_vertex_animation_reconnects_every_frame(self):
        graph=self.graph(True);scene=m.Scene();scene.add(graph)
        seen=[]
        graph.add_updater(lambda obj,dt:(self.connected(obj),seen.append(dt)),call=False)
        scene.play(graph.vertices['b'].animate.shift((1,2,1)),run_time=.25,rate_func=m.linear)
        self.assertTrue(seen);self.connected(graph)

    def test_layout_animation_straight_midpoint_and_target_ownership(self):
        graph=self.graph(True)
        start=graph.get_layout()
        target={'a':(0,2,0),'b':(-1,-1,1),'c':(2,-1,0)}
        anim=graph.animate_layout(target,layout_scale=1,rate_func=m.linear)
        self.assertIsInstance(anim,NetworkLayoutAnimation)
        self.assertTrue(m._requires_python_animation(anim))
        anim.begin();anim.interpolate(.5)
        for name in start:
            np.testing.assert_allclose(graph.vertices[name].get_center(),(start[name]+target[name])/2,atol=2e-6)
        self.connected(graph);anim.finish();self.connected(graph)
        self.assertFalse(vars(graph).get('_is_animating',False))

    def test_queued_layout_preserves_live_shapes_styles_and_labels_at_each_begin(self):
        graph=self.graph(True)
        destination={'a':(0,2,0),'b':(-1,-1,1),'c':(2,-1,0)}
        family=tuple(graph.get_family())
        records=[obj.data.copy() for obj in family]
        animation=graph.animate_layout(destination,layout_scale=1,rate_func=m.linear)
        self.assertEqual(tuple(graph.get_family()),family)
        for obj,before in zip(family,records):
            np.testing.assert_array_equal(obj.data,before)

        # The same planned layout can start after arbitrary earlier motion,
        # and can be replayed after the previous destination was reached.
        for color,stretch,offset in ((m.RED,1.75,(1,.5,0)),(m.GREEN,.6,(-1,2,.5))):
            vertex=graph.vertices['a']
            vertex.stretch(stretch,0).set_color(color)
            graph.get_edge('a','b').set_stroke(m.TEAL,7)
            graph.labels['a'].set_color(m.YELLOW)
            graph.shift(offset)
            shapes={name:dot.get_points().copy()-dot.get_center()
                    for name,dot in graph.vertices.items()}
            start=graph.get_layout()
            animation.begin()
            for alpha in (0,.25,.5,1):
                animation.interpolate(alpha)
                self.assertEqual(vertex.get_color(),color)
                self.assertEqual(graph.get_edge('a','b').get_stroke_color(),m.TEAL)
                self.assertAlmostEqual(graph.get_edge('a','b').get_stroke_width(),7)
                self.assertEqual(graph.labels['a'].get_color(),m.YELLOW)
                for name,dot in graph.vertices.items():
                    np.testing.assert_allclose(dot.get_points()-dot.get_center(),shapes[name],atol=3e-6)
                    expected=(1-alpha)*start[name]+alpha*np.asarray(destination[name])
                    np.testing.assert_allclose(dot.get_center(),expected,atol=3e-6)
                self.connected(graph)
            animation.finish()
            self.assertEqual(tuple(graph.get_family()),family)
            for obj in family:
                self.assertFalse(vars(obj).get('_is_animating',False))

    def test_layout_in_succession_preserves_predecessor_geometry_and_color(self):
        graph=self.graph();scene=m.Scene();scene.add(graph)
        vertex=graph.vertices['a']
        width=vertex.get_width()
        destination={'a':(-2,1,0),'b':(0,-1,0),'c':(2,1,0)}
        queued=graph.animate_layout(destination,layout_scale=1,rate_func=m.linear)
        scene.play(m.Succession(
            vertex.animate.set_color(m.RED).scale(2),queued,
        ),run_time_frames=6)
        self.assertEqual(vertex.get_color(),m.RED)
        self.assertAlmostEqual(vertex.get_width(),2*width,places=5)
        for name,point in destination.items():
            np.testing.assert_allclose(graph.vertices[name].get_center(),point,atol=3e-6)
        self.connected(graph)

    def test_explicit_layout_graph_retains_transform_target_appearance(self):
        graph=self.graph()
        target=graph.copy().change_layout('circular',layout_scale=3)
        animation=NetworkLayoutAnimation(graph,target,rate_func=m.linear)
        target.vertices['a'].scale(1.5).set_color(m.RED)
        graph.vertices['a'].set_color(m.GREEN)
        target_records=[obj.data.copy() for obj in target.get_family()]
        animation.begin();animation.finish()
        self.assertEqual(graph.vertices['a'].get_color(),m.RED)
        self.assertAlmostEqual(graph.vertices['a'].get_width(),target.vertices['a'].get_width(),places=5)
        self.connected(graph)
        for obj,before in zip(target.get_family(),target_records):
            np.testing.assert_array_equal(obj.data,before)

    def test_explicit_layout_refuses_changed_target_before_mutating_either_graph(self):
        for method in ('begin','create_target'):
            with self.subTest(method=method):
                graph=self.graph(True)
                target=graph.copy().change_layout('circular',layout_scale=3)
                animation=NetworkLayoutAnimation(graph,target,rate_func=m.linear)
                target.add_edges(('c','extra'))
                snapshots=[]
                for owner in (graph,target):
                    family=tuple(owner.get_family())
                    snapshots.append((owner,family,[obj.data.copy() for obj in family]))
                with self.assertRaisesRegex(RuntimeError,'topology changed'):
                    getattr(animation,method)()
                for owner,family,records in snapshots:
                    self.assertEqual(tuple(owner.get_family()),family)
                    for obj,before in zip(family,records):
                        np.testing.assert_array_equal(obj.data,before)
                        self.assertFalse(vars(obj).get('_is_animating',False))

    def test_curved_layout_paths_reconnect_edges_after_interpolation(self):
        graph=self.graph(True)
        anim=graph.animate_layout('shell',layout_scale=2,layout_config={'shells':[['a'],['b','c']]},
                                  path_arc=np.pi/2,rate_func=m.linear)
        anim.begin()
        for alpha in (0,.25,.7,1,.5):
            anim.interpolate(alpha);self.connected(graph)
        anim.finish()

    def test_plain_builder_and_successive_layouts(self):
        graph=self.graph();scene=m.Scene();scene.add(graph)
        scene.play(graph.animate.change_layout('circular',layout_scale=2),run_time=.125,rate_func=m.linear)
        self.connected(graph)
        scene.play(m.Succession(graph.animate_layout('spring',layout_config={'seed':2},run_time=.125),
                               graph.animate_layout('circular',layout_scale=1,run_time=.125)))
        np.testing.assert_allclose(graph.vertices['a'].get_center(),(1,0,0),atol=2e-6)
        self.connected(graph)

    def test_coincident_vertices_can_separate_again(self):
        graph=self.graph()
        graph.set_vertex_positions({'a':(0,0),'b':(0,0)})
        graph.set_vertex_positions({'a':(2,3),'b':(-2,-3)})
        self.connected(graph)
        self.assertGreater(graph.get_edge('a','b').get_arc_length(),7)

    def test_affine_transforms_and_repeated_refresh_do_not_drift(self):
        graph=NetworkGraph(edges=[('a','b'),('b','b')],layout='circular',labels=True)
        graph.apply_matrix([[1,.5,0],[0,2,.2],[0,0,1]]).rotate(.6,axis=m.RIGHT).shift((2,-1,3))
        before=graph.get_layout()
        for _ in range(5):graph.refresh_edges();self.connected(graph)
        for name,p in before.items():np.testing.assert_array_equal(graph.get_layout()[name],p)

    def test_copy_deepcopy_pickle_remap_native_groups_and_updaters(self):
        original=self.graph(True);before=original.get_layout()
        for duplicate in (original.copy(),copy.deepcopy(original),pickle.loads(pickle.dumps(original))):
            self.assertIsNot(duplicate.vertices['a'],original.vertices['a'])
            duplicate.vertices['a'].shift((3,0,0));duplicate.update(0)
            self.connected(duplicate)
            for name,p in before.items():np.testing.assert_array_equal(original.get_layout()[name],p)

    def test_scene_checkpoint_restores_layout_and_connected_edges(self):
        graph=self.graph(True);scene=m.Scene();scene.add(graph)
        before=graph.get_layout();state=scene.get_state()
        graph.change_layout('spring',seed=7);scene.restore_state(state)
        graph=scene.mobjects[1];graph.refresh_edges();self.connected(graph)
        for name,p in before.items():np.testing.assert_allclose(graph.get_layout()[name],p,atol=2e-6)

    def test_bad_inputs_do_not_move_existing_vertices(self):
        graph=self.graph();before={name:dot.data.copy() for name,dot in graph.vertices.items()}
        for positions in ({'unknown':(0,0)}, {'a':(0,0),'b':(np.nan,0)}, {'a':(1+2j,0)}):
            with self.assertRaises((TypeError,ValueError)):graph.set_vertex_positions(positions)
        for layout in ({'a':(0,0)},'unknown'):
            with self.assertRaises((TypeError,ValueError)):graph.change_layout(layout)
        for name,data in before.items():np.testing.assert_array_equal(graph.vertices[name].data,data)

    def test_host_iterables_are_bounded_and_empty_graph_works(self):
        self.assertEqual(NetworkGraph(layout='circular').node_names,())
        calls=[]
        def labels():
            for i in itertools.count():calls.append(i);yield str(i)
        with self.assertRaises(ValueError):NetworkGraph(labels())
        self.assertEqual(len(calls),1025)
        with self.assertRaises(ValueError):NetworkGraph(edges=itertools.repeat(('a','b')))
        with self.assertRaises(TypeError):NetworkGraph('abc')

    def test_callback_failure_releases_animation_for_retry(self):
        graph=self.graph();scene=m.Scene();scene.add(graph)
        error=RuntimeError('authored path failed')
        def fail(a,b,t):raise error
        anim=graph.animate_layout('spring',path_func=fail)
        with self.assertRaises(RuntimeError) as caught:scene.play(anim,run_time=.125)
        self.assertIs(caught.exception,error)
        self.assertFalse(vars(graph).get('_is_animating',False))
        scene.play(graph.animate_layout('circular'),run_time=.125)
        self.connected(graph)

    def test_live_topology_edits_preserve_survivors_and_native_views(self):
        graph=self.graph(True);scene=m.Scene();scene.add(graph)
        a=graph.vertices['a'];edge=graph.get_edge('a','b');label=graph.labels['a']
        edge.set_stroke(m.RED,5);view=edge.get_points();note=m.Square(.2);a.add(note)
        callback=lambda obj,dt:None
        a.add_updater(callback,call=False)
        self.assertIs(graph.add_edges(('b','a'),('c','d'),('d','d'),positions={'d':(2,2)}),graph)
        self.assertEqual(graph.node_names,('a','b','c','d'))
        self.assertEqual(len(graph.edges),4)
        self.assertIs(graph.vertices['a'],a);self.assertIs(graph.labels['a'],label)
        self.assertIs(graph.get_edge('b','a'),edge);self.assertIs(a[0],note)
        self.assertIs(a.updaters[0],callback);self.assertEqual(edge.get_stroke_color(),m.RED)
        graph.set_vertex_positions({'b':(0,2)})
        np.testing.assert_allclose(view,edge.get_points(),atol=2e-6)
        self.assertIs(graph.vertices['d']._scene,scene)
        self.assertEqual(tuple(scene.mobjects),(scene.frame,graph));self.assertEqual(scene.get_time(),0)
        self.connected(graph)
        graph.remove_vertices('c');graph.remove_edges(('b','a'))
        self.assertEqual(graph.node_names,('a','b','d'))
        self.assertEqual(graph.edge_pairs,(('d','d'),))
        self.assertIs(graph.vertices['a'],a);self.assertGreater(edge.get_num_points(),0)
        self.connected(graph)

    def test_topology_replacement_reorders_without_replacing_surviving_objects(self):
        graph=self.graph(True);old=graph.vertices;edge=graph.get_edge('a','b')
        graph.set_graph(['c','b','a'],[('b','a')],positions={'a':(3,2,1)})
        self.assertEqual(graph.node_names,('c','b','a'))
        self.assertIs(graph.get_edge('a','b'),edge)
        for name,obj in old.items():self.assertIs(graph.vertices[name],obj)
        self.connected(graph)
        graph.set_graph();self.assertEqual(graph.node_names,());self.assertEqual(graph.edge_pairs,())
        graph.add_edges(('x','y'),positions={'x':(-1,0),'y':(1,0)})
        self.assertEqual(set(graph.labels),{'x','y'});self.connected(graph)

    def test_topology_setter_failures_restore_members_and_world_geometry(self):
        for bound in (False, True):
            for operation in ('vertex-group', 'label-group', 'vertex', 'edge', 'label'):
                with self.subTest(bound=bound, operation=operation):
                    graph = self.graph(labels=True)
                    scene = m.Scene().add(graph) if bound else None
                    graph.shift((1.25, -.75, .5))
                    graph.refresh_edges()
                    roots = tuple(scene.mobjects) if bound else ()
                    old_family = tuple(graph.get_family())
                    old_records = [member.data.copy() for member in old_family]
                    old_catalogs = (graph.node_names, graph.edge_pairs, tuple(graph.labels))
                    if operation == 'vertex-group':
                        obj, method = graph._vertex_group, 'set_submobjects'
                    elif operation == 'label-group':
                        obj, method = graph._label_group, 'set_submobjects'
                    elif operation == 'vertex':
                        obj, method = graph.vertices['a'], 'move_to'
                    elif operation == 'edge':
                        obj, method = graph.get_edge('a', 'b'), 'set_points_as_corners'
                    else:
                        obj, method = graph.labels['b'], 'move_to'
                    original = getattr(obj, method)
                    failure = RuntimeError(operation)
                    def fail_after_write(*args, **kwargs):
                        delattr(obj, method)
                        original(*args, **kwargs)
                        raise failure
                    setattr(obj, method, fail_after_write)
                    def edit():
                        return graph.set_graph(('a', 'b', 'd'), (('b', 'a'), ('a', 'd')),
                                               positions={'a': (4, 3, 1), 'd': (-2, 1, 0)})
                    with self.assertRaises(RuntimeError) as caught:
                        edit()
                    self.assertIs(caught.exception, failure)
                    self.assertEqual((graph.node_names, graph.edge_pairs, tuple(graph.labels)), old_catalogs)
                    self.assertEqual(tuple(graph.get_family()), old_family)
                    for member, records in zip(old_family, old_records):
                        np.testing.assert_array_equal(member.data, records)
                    self.connected(graph)
                    if bound:
                        self.assertEqual(tuple(scene.mobjects), roots)
                    self.assertIs(edit(), graph)
                    self.connected(graph)

    def test_invalid_topology_inputs_leave_existing_graph_intact(self):
        graph=self.graph(True);before=tuple(graph.get_family())
        records=[obj.data.copy() for obj in before]
        calls=[lambda:graph.add_edges(('c','d'),positions={'d':(np.nan,0)}),
               lambda:graph.set_graph(['a'],[('a',)]),
               lambda:graph.remove_vertices('absent'),lambda:graph.remove_edges(('a','c')),
               lambda:graph.set_graph(itertools.repeat('n'))]
        for call in calls:
            with self.assertRaises((TypeError,ValueError)):call()
            self.assertEqual(tuple(graph.get_family()),before)
            for obj,data in zip(before,records):np.testing.assert_array_equal(obj.data,data)
        graph.add_edges(('c','d'));self.connected(graph)

    def test_topology_copy_and_scene_snapshot_have_independent_catalogs(self):
        graph=self.graph(True);scene=m.Scene();scene.add(graph);state=scene.get_state()
        duplicate=graph.copy();duplicate.remove_vertices('a');duplicate.add_edges(('b','d'))
        self.assertEqual(graph.node_names,('a','b','c'));self.connected(graph);self.connected(duplicate)
        graph.remove_vertices('b');graph.add_edges(('a','d'))
        scene.restore_state(state);restored=scene.mobjects[1]
        self.assertEqual(restored.node_names,('a','b','c'))
        self.assertEqual(restored.edge_pairs,(('a','b'),('b','c')))
        restored.refresh_edges();self.connected(restored)

    def test_topology_reentry_and_active_animation_refuse_and_recover(self):
        graph=self.graph()
        def vertices():
            graph.add_edges(('b','new'))
            yield 'a'
        with self.assertRaises(RuntimeError):graph.set_graph(vertices())
        self.assertEqual(graph.node_names,('a','b','c'))
        animation=graph.animate_layout('circular');animation.begin()
        with self.assertRaises(RuntimeError):graph.add_edges(('a','new'))
        animation.finish();graph.add_edges(('a','new'));self.connected(graph)
        self.assertIn('new',graph.vertices)

    def test_topology_animation_moves_and_crossfades_live_subgraphs(self):
        graph = self.graph(labels=True)
        a, b, c = (graph.vertices[name] for name in 'abc')
        ab, bc = graph.get_edge('a', 'b'), graph.get_edge('b', 'c')
        label_b = graph.labels['b']
        mark = m.Dot(c.get_center(), radius=.025, color=m.YELLOW)
        c.add(mark)
        original = c.data.copy()
        target = np.array([2., 1., 0.])
        animation = graph.animate_graph(['d', 'b', 'a'], [('b', 'a'), ('a', 'd')],
                                        positions={'b':target, 'd':(-2, -1)}, rate_func=m.linear)
        start = b.get_center().copy()
        animation.begin()
        d = graph.vertices['d']
        self.assertAlmostEqual(d.get_fill_opacity(), 0)
        animation.interpolate(.5)
        self.assertAlmostEqual(d.get_fill_opacity(), .5, places=5)
        self.assertAlmostEqual(c.get_fill_opacity(), .5, places=5)
        np.testing.assert_allclose(b.get_center(), (start + target) / 2, atol=2e-6)
        self.connected(graph)
        animation.finish()
        self.assertEqual(graph.node_names, ('d','b','a'))
        self.assertEqual(graph.edge_pairs, (('b','a'), ('a','d')))
        self.assertIs(graph.vertices['a'], a)
        self.assertIs(graph.vertices['b'], b)
        self.assertIs(graph.vertices['d'], d)
        self.assertIs(graph.labels['b'], label_b)
        self.assertIs(graph.get_edge('a','b'), ab)
        self.assertNotIn(bc, graph._edge_group.submobjects)
        self.assertIs(c.submobjects[-1], mark)
        np.testing.assert_array_equal(c.data, original)
        np.testing.assert_allclose(b.get_center(), target, atol=2e-6)
        self.connected(graph)

    def test_topology_builder_return_abort_partial_and_stale_inputs(self):
        graph = self.graph()
        held = graph.vertices['c']
        original = held.data.copy()
        remove = graph.animate(rate_func=m.there_and_back).remove_vertices('c').build()
        remove.begin(); remove.interpolate(.5); remove.finish()
        self.assertIs(graph.vertices['c'], held)
        np.testing.assert_array_equal(held.data, original)
        add = graph.animate(rate_func=m.linear).add_edges(('a','d'),positions={'d':(2,1)}).build()
        add.begin(); add.interpolate(.5); add.abort()
        self.assertEqual(graph.node_names, ('a','b','c'))
        self.assertIs(graph.vertices['c'], held)
        add.begin(); add.finish()
        self.assertIn(('a','d'), graph.edges)
        partial = graph.animate_graph(['a'], [], final_alpha_value=.5, rate_func=m.linear)
        partial.begin(); partial.finish()
        self.assertAlmostEqual(held.get_fill_opacity(), .5, places=5)
        self.connected(graph)
        stale = graph.animate.remove_edges(('a','b')).build()
        graph.remove_edges(('a','b'))
        with self.assertRaisesRegex(RuntimeError, 'topology changed'):
            stale.begin()

    def test_failed_path_releases_union_and_preserves_shared_annotations(self):
        graph = self.graph()
        a, c = (graph.vertices[name] for name in ('a','c'))
        annotation = m.Dot(radius=.03, color=m.YELLOW)
        a.add(annotation); c.add(annotation)
        before = tuple((member, member.data.copy()) for member in graph.get_family())
        def fail(start, end, alpha):
            if .1 < alpha < .9:
                raise ValueError('custom graph path failed')
            return (1-alpha) * start + alpha * end
        edit = graph.animate_graph(['a','d'], [('a','d')], positions={'d':(2,1)},
                                   path_func=fail, rate_func=m.linear)
        edit.begin()
        with self.assertRaisesRegex(ValueError, 'custom graph path failed'):
            edit.interpolate(.5)
        self.assertEqual(graph.node_names, ('a','b','c'))
        self.assertIs(a.submobjects[-1], c.submobjects[-1])
        for member, records in before:
            np.testing.assert_array_equal(member.data, records)
        next_edit = graph.animate.remove_vertices('c').build()
        next_edit.begin(); next_edit.interpolate(.5)
        self.assertAlmostEqual(annotation.get_fill_opacity(), 1)
        next_edit.finish()
        self.assertIs(a.submobjects[-1], annotation)
        self.assertAlmostEqual(annotation.get_fill_opacity(), 1)

    def test_scene_play_topology_edits_publish_matching_native_frames(self):
        outputs = []
        for team in (1, 4):
            class Rewire(m.Scene):
                def construct(self):
                    self.graph = NetworkGraph(['a','b'], [('a','b')], layout={'a':(-1,0),'b':(1,0)},
                                              layout_scale=1, labels=True)
                    self.add(self.graph)
                    self.play(self.graph.animate(run_time=1, rate_func=m.linear).set_graph(
                        ['a','c'], [('a','c')], positions={'a':(-.4,.6),'c':(1.2,-.8)}))
            scene = Rewire()
            with tempfile.TemporaryDirectory() as folder:
                output = Path(folder) / 'frames'
                result = scene.render(output, format='png_sequence', resolution=(128,72), fps=8, threads=team)
                self.assertEqual(scene.graph.node_names, ('a','c'))
                self.connected(scene.graph)
                frames = [path.read_bytes() for path in sorted(output.glob('*.png'))]
                self.assertEqual((result.frame_count,len(frames)), (8,8))
                self.assertGreater(len(set(frames)),3)
                outputs.append(frames)
        self.assertEqual(outputs[0],outputs[1])

    def test_updater_can_publish_connectivity_without_resetting_scene_clock(self):
        graph=self.graph();scene=m.Scene();scene.add(graph)
        tracker=m.ValueTracker(0);changed=[]
        def update(obj,dt):
            if tracker.get_value()>=.5 and not changed:
                obj.add_edges(('a','d'),positions={'d':(2,2,0)})
                obj.remove_vertices('b');changed.append(dt)
            self.connected(obj)
        graph.add_updater(update,call=False)
        scene.play(tracker.animate.set_value(1),run_time=.25,rate_func=m.linear)
        self.assertEqual(len(changed),1);self.assertIn('d',graph.vertices)
        self.assertNotIn('b',graph.vertices);self.assertGreater(scene.get_time(),0)

    def test_rendered_motion_matches_independent_geometry_at_one_four_threads(self):
        start={'a':(-2,0,0),'b':(2,0,0)};end={'a':(0,1,0),'b':(1,-1,0)}
        class Actual(m.Scene):
            def construct(self):
                graph=NetworkGraph(start,[('a','b')],layout=start,layout_scale=1,
                                   vertex_config={'radius':.125})
                self.add(graph)
                self.play(graph.animate_layout(end,layout_scale=1,rate_func=m.linear),run_time=.5)
        class Expected(m.Scene):
            def construct(self):
                tracker=m.ValueTracker(0)
                line=m.Line(start['a'],start['b'],stroke_color=m.GREY_B,stroke_width=2.5)
                a=m.Dot(start['a'],radius=.125,color=m.BLUE_D)
                b=m.Dot(start['b'],radius=.125,color=m.BLUE_D)
                group=m.VGroup(line,a,b)
                def update(obj):
                    alpha=tracker.get_value()
                    pa=(1-alpha)*np.array(start['a'])+alpha*np.array(end['a'])
                    pb=(1-alpha)*np.array(start['b'])+alpha*np.array(end['b'])
                    a.move_to(pa);b.move_to(pb);line.set_points_as_corners([pa,pb])
                group.add_updater(update,call=False);self.add(group)
                self.play(tracker.animate.set_value(1),run_time=.5,rate_func=m.linear)
        with tempfile.TemporaryDirectory() as directory:
            outputs=[]
            for threads in (1,4):
                paths=[Path(directory)/f'{name}-{threads}.y4m' for name in ('actual','expected')]
                for cls,path in zip((Actual,Expected),paths):
                    receipt=cls().render(path,format='y4m',resolution=(96,54),fps=8,threads=threads)
                    self.assertEqual(receipt.frame_count,4)
                self.assertEqual(paths[0].read_bytes(),paths[1].read_bytes())
                outputs.append(paths[0].read_bytes())
            self.assertEqual(outputs[0],outputs[1])


class NetworkAnimationTests(unittest.TestCase):
    def graph(self):
        return NetworkGraph(
            ['r','z','a','m','b','isolated'],
            [('r','z'),('r','a'),('z','m'),('a','b'),('m','b'),('r','r')],
            layout='circular', layout_scale=2,
        )

    def test_traversal_follows_native_order_without_moving_graph(self):
        for order,expected in [('breadth_first',('r','z','a','m','b')),
                               ('depth_first',('r','z','m','b','a'))]:
            graph=self.graph();scene=m.Scene();scene.add(graph)
            animation=graph.animate_traversal('r',order=order,color=m.RED)
            self.assertIsInstance(animation,TraverseGraph)
            self.assertEqual(animation.visit_order,expected)
            self.assertIs(animation.mobject,graph)
            graph.shift((1,.5,0))
            points=[obj.get_points().copy() for obj in graph.get_family()]
            edges=[obj.data.copy() for obj in graph.edges.values()]
            animation.begin()
            for completed in range(len(expected)+1):
                animation.interpolate(completed/len(expected))
                for index,name in enumerate(expected):
                    self.assertEqual(graph.vertices[name].get_color(),
                                     m.RED if index<completed else m.BLUE_D)
                self.assertEqual(graph.vertices['isolated'].get_color(),m.BLUE_D)
                for obj,before in zip(graph.get_family(),points):
                    np.testing.assert_array_equal(obj.get_points(),before)
                for obj,before in zip(graph.edges.values(),edges):
                    np.testing.assert_array_equal(obj.data,before)
            animation.finish();animation.clean_up_from_scene(scene)
            self.assertEqual(tuple(scene.mobjects),(scene.frame,graph))
            self.assertFalse(vars(graph).get('_is_animating',False))

    def test_isolated_and_invalid_traversals(self):
        graph=self.graph()
        self.assertEqual(graph.animate_traversal('isolated').visit_order,('isolated',))
        for root,order in [('missing','breadth_first'),('r','random')]:
            with self.assertRaises(ValueError):graph.animate_traversal(root,order=order)
        with self.assertRaises(TypeError):TraverseGraph(m.VGroup(),'r')

    def test_flow_has_native_proportional_durations_and_owned_overlay(self):
        graph=self.graph();scene=m.Scene();scene.add(graph)
        family=tuple(graph.get_family());before=[obj.data.copy() for obj in family]
        flow=graph.animate_flow([('z','r',1),('r','r',3)],run_time=4)
        self.assertIsInstance(flow,FlowAlongEdges)
        self.assertEqual(flow.durations,(.25,.75))
        self.assertEqual([(start,end) for _,start,end in flow.anims_with_timings],
                         [(0,.25),(.25,1)])
        self.assertEqual(tuple(flow.mobject),flow.pulses)
        scene.add(flow.mobject);flow.begin()
        for alpha in (0,.125,.25,.5,.875,1):
            flow.interpolate(alpha)
            for obj,data in zip(family,before):np.testing.assert_array_equal(obj.data,data)
        flow.finish();flow.clean_up_from_scene(scene)
        self.assertEqual(tuple(scene.mobjects),(scene.frame,graph))
        self.assertEqual(tuple(graph.get_family()),family)
        for obj,data in zip(family,before):np.testing.assert_array_equal(obj.data,data)

    def test_flow_freezes_live_reversed_paths_and_source_uniforms_at_begin(self):
        graph=NetworkGraph(['a','b'],[('a','b'),('a','a')],
                           layout={'a':(-2,0),'b':(2,0)},layout_scale=1)
        edge=graph.get_edge('a','b');edge.uniforms['is_fixed_in_frame']=.5
        edge.set_stroke(m.RED,3);edge.add(m.Square(.1))
        flow=graph.animate_flow([('b','a',1),('a','a',1)],time_width=.25)
        graph.shift((0,1,0));scene=m.Scene();scene.add(graph,flow.mobject)
        flow.begin();flow.interpolate(.25)
        pulse=flow.pulses[0]
        self.assertEqual(len(pulse),0)
        self.assertEqual(len(flow.pulses[1]),0)
        self.assertEqual(pulse.uniforms['is_fixed_in_frame'],.5)
        self.assertGreater(pulse.get_start()[0],pulse.get_end()[0])
        np.testing.assert_allclose([pulse.get_start()[1],pulse.get_end()[1]],[1,1],atol=1e-6)
        graph.shift((0,2,0));flow.interpolate(.25)
        np.testing.assert_allclose([pulse.get_start()[1],pulse.get_end()[1]],[1,1],atol=1e-6)
        self.assertEqual(edge.get_stroke_color(),m.RED)
        flow.finish();flow.clean_up_from_scene(scene)

    def test_animation_refuses_stale_topology_without_replacing_members(self):
        for factory in (lambda g:g.animate_traversal('r'),
                        lambda g:g.animate_flow([('r','z',1)]),
                        lambda g:g.animate_layout('circular')):
            graph=self.graph();scene=m.Scene();scene.add(graph)
            animation=factory(graph);graph.remove_vertices('b')
            family=tuple(graph.get_family());before=[obj.data.copy() for obj in family]
            with self.assertRaisesRegex(RuntimeError,'topology changed'):animation.begin()
            self.assertEqual(tuple(graph.get_family()),family)
            for obj,data in zip(family,before):np.testing.assert_array_equal(obj.data,data)

    def test_flow_validates_before_graph_mutation_and_bounds_iterables(self):
        graph=self.graph();family=tuple(graph.get_family());before=[obj.data.copy() for obj in family]
        invalid=[[],[('r','z',0)],[('r','z',-1)],[('r','z',float('nan'))],
                 [('r','z',float('inf'))],[('r','isolated',1)],
                 [('r','z',1),('r','z',1e-300)],[('r','z')]]
        for steps in invalid:
            with self.assertRaises(ValueError):graph.animate_flow(steps)
        for option in ({'run_time':0},{'stroke_width':float('inf')},{'time_width':0},
                       {'run_time':1,'run_time_frames':2}):
            with self.assertRaises(ValueError):graph.animate_flow([('r','z',1)],**option)
        count=[]
        def visits():
            for i in itertools.count():count.append(i);yield ('r','z',1)
        with self.assertRaises(ValueError):graph.animate_flow(visits())
        self.assertEqual(len(count),8193)
        for obj,data in zip(family,before):np.testing.assert_array_equal(obj.data,data)

    def test_flow_refuses_foreign_scene_and_failure_releases_overlay(self):
        graph=self.graph();owner=m.Scene();owner.add(graph)
        foreign=m.Scene();flow=graph.animate_flow([('r','z',1)])
        with self.assertRaisesRegex(RuntimeError,'same scene'):
            foreign.play(flow,run_time_frames=3)
        self.assertIs(graph._scene,owner)
        self.assertEqual(tuple(foreign.mobjects),(foreign.frame,))
        error=RuntimeError('the authored flow callback failed')
        class BrokenFlow(FlowAlongEdges):
            def interpolate(self,alpha):
                super().interpolate(alpha)
                if alpha>.1:raise error
        broken=BrokenFlow(graph,[('r','z',1)])
        with self.assertRaises(RuntimeError) as caught:owner.play(broken,run_time_frames=4)
        self.assertIs(caught.exception,error)
        self.assertEqual(tuple(owner.mobjects),(owner.frame,graph))
        for obj in graph.get_family():
            self.assertFalse(vars(obj).get('_is_animating',False))
            self.assertFalse(obj._is_updating_suspended())
        owner.play(graph.animate_flow([('r','z',1)]),run_time_frames=4)
        self.assertEqual(tuple(owner.mobjects),(owner.frame,graph))

    def test_exact_frame_overrides_and_authored_hooks_use_normal_group_lifecycle(self):
        graph=self.graph();scene=m.Scene();scene.add(graph);events=[]
        class AuthoredTraversal(TraverseGraph):
            def begin(self):events.append('begin');return super().begin()
            def finish(self):events.append('finish');return super().finish()
            def clean_up_from_scene(self,scene):
                events.append('cleanup');return super().clean_up_from_scene(scene)
        animation=AuthoredTraversal(graph,'r',run_time_frames=11)
        scene.play(m.AnimationGroup(animation),run_time_frames=7)
        self.assertEqual(scene.get_time(),7/scene._frame_rate())
        self.assertEqual(events,['begin','finish','cleanup'])
        self.assertEqual(animation.run_time_frames,11)
        self.assertEqual(graph.vertices['b'].get_color(),m.YELLOW)

    def test_flow_cleanup_inside_default_groups_keeps_surviving_siblings(self):
        graph=self.graph();other=m.Square(.3);scene=m.Scene();scene.add(graph,other)
        flow=graph.animate_flow([('r','z',1)],run_time_frames=3)
        for compose,frames in ((m.AnimationGroup,3),(m.Succession,6)):
            before=scene.get_time()
            scene.play(compose(flow,m.FadeToColor(other,m.RED,run_time_frames=3)))
            self.assertAlmostEqual(scene.get_time()-before,frames/scene._frame_rate(),places=14)
            self.assertEqual(tuple(scene.mobjects),(scene.frame,graph,other))
            self.assertFalse(any(pulse in root.get_family()
                                 for root in scene.mobjects for pulse in flow.pulses))


def _run_tests(test_cases):
    stream=io.StringIO()
    result=unittest.TextTestRunner(stream=stream,verbosity=2).run(
        unittest.TestSuite(unittest.defaultTestLoader.loadTestsFromTestCase(case)
                           for case in test_cases))
    if not result.wasSuccessful():raise AssertionError(stream.getvalue())
    print(stream.getvalue())
    return result.testsRun


def run_network_scene_acceptance():
    return _run_tests((NetworkSceneTests,NetworkAnimationTests))


def _render_network_animation(directory,threads,kind,reproducible):
    scene=m.Scene();events=[];fps=24
    graph=NetworkGraph(['a','b','c','isolated'],
                       [('a','b'),('b','c'),('a','a')],layout='circular')
    family=tuple(graph.get_family())
    source={'network_graph.py':Path(__file__).read_bytes()} if reproducible else None
    if kind=='flow':
        class AuthoredFlow(FlowAlongEdges):
            def begin(self):events.append('begin');return super().begin()
            def finish(self):events.append('finish');return super().finish()
            def clean_up_from_scene(self,scene):
                events.append('cleanup');return super().clean_up_from_scene(scene)
        animation=AuthoredFlow(graph,[('b','a',1),('a','a',2),('b','c',1)],
                               run_time_frames=12,stroke_width=9,time_width=.5)
        duration=12
    else:
        animation=graph.animate_traversal('a',order='depth_first',run_time_frames=10)
        duration=10
    with scene.render_session(directory,format='png_sequence',resolution=(128,72),
                              fps=fps,threads=threads,reproducible=reproducible,
                              sources=source) as session:
        scene.add(graph);scene.wait(1/fps)
        before=[obj.data.copy() for obj in family]
        group=m.AnimationGroup(animation) if kind=='flow' else \
            m.AnimationGroup(animation,group=animation.mobject)
        scene.play(group)
        scene.wait(1/fps)
    frames=[path.read_bytes() for path in sorted(directory.glob('*.png'))]
    assert session.result.certified is reproducible
    assert session.result.frame_count==len(frames)==duration+2
    assert scene.get_time()==(duration+2)/fps
    assert len(set(frames))>2, 'the animation did not change rendered pixels'
    assert tuple(scene.mobjects)==(scene.frame,graph)
    assert tuple(graph.get_family())==family
    if kind=='flow':
        assert events==['begin','finish','cleanup'],events
        assert frames[0]==frames[-1], 'pulse cleanup did not restore graph pixels'
        for obj,data in zip(family,before):np.testing.assert_array_equal(obj.data,data)
    else:
        assert frames[0]!=frames[-1]
        assert animation.visit_order==('a','b','c')
        for name in animation.visit_order:assert graph.vertices[name].get_color()==m.YELLOW
        assert graph.vertices['isolated'].get_color()==m.BLUE_D
    return frames


def run_network_animation_acceptance(root=None,reproducible=True):
    """Installed wheels certify these PNGs; embedded Gauntlet uses standard mode."""
    cases=_run_tests((NetworkAnimationTests,))
    if root is None:
        with tempfile.TemporaryDirectory() as directory:
            return _network_animation_replays(Path(directory),reproducible,cases)
    return _network_animation_replays(Path(root),reproducible,cases)


def _network_animation_replays(root,reproducible,cases):
    frame_count=0;replays=0
    for kind in ('flow','traversal'):
        baseline=None
        for threads in (1,4,16):
            frames=_render_network_animation(root/f'{kind}-{threads}',threads,kind,reproducible)
            if baseline is None:baseline=frames
            else:assert frames==baseline,(kind,threads)
            frame_count+=len(frames);replays+=1
    return cases,frame_count,replays

if __name__=='__main__':
    run_network_scene_acceptance()
    run_network_animation_acceptance()
