"""Animatable undirected networks over Atlas layouts and native scene geometry.

This enhanced front door needs no Python networkx installation. Atlas owns
layout arithmetic and its seeded RNG; existing mobjects own all drawn records.
"""
from __future__ import annotations

from collections.abc import Mapping
import copy
import itertools
import math

import numpy as np
import manimlib as m

_MAX_NODES = 1024
_MAX_EDGES = 8192
_EDITING = set()


def _bounded(values, limit, name):
    if isinstance(values, (str, bytes)):
        raise TypeError(name + ' must be an iterable, not a string')
    items = list(itertools.islice(iter(values), limit + 1))
    if len(items) > limit:
        raise ValueError(name + ' exceeds its item budget')
    return items


def _inputs(vertices, edges):
    names = _bounded(vertices, _MAX_NODES, 'network vertices')
    pairs = []
    for edge in _bounded(edges, _MAX_EDGES, 'network edges'):
        pair = _bounded(edge, 2, 'edge endpoints')
        if len(pair) != 2:
            raise ValueError('each network edge needs two endpoints')
        pairs.append(tuple(pair))
    if any(not isinstance(name, str) for name in names):
        raise TypeError('network vertex labels must be strings')
    if any(not isinstance(name, str) for pair in pairs for name in pair):
        raise TypeError('network edge labels must be strings')
    return names, pairs


def _point(value):
    values = _bounded(value, 3, 'network position')
    if len(values) not in (2, 3):
        raise ValueError('network positions need two or three components')
    array = np.asarray(values)
    if array.dtype.kind not in 'biuf':
        raise TypeError('network positions must be real numeric coordinates')
    result = np.zeros(3, dtype=float)
    result[:len(values)] = array
    if not np.isfinite(result).all() or np.any(np.abs(result) > np.finfo(np.float32).max):
        raise ValueError('network positions must be finite and f32-representable')
    return result


def _layout(names, pairs, layout, scale, center, options):
    native = getattr(m, '_network_graph_layout', None)
    if native is None:
        raise ImportError('this wheel does not contain the native network layout bridge')
    scale = float(scale)
    if not math.isfinite(scale) or scale <= 0:
        raise ValueError('layout_scale must be finite and positive')
    center = _point(center)
    options = dict(options)
    if 'shells' in options:
        groups = _bounded(options['shells'], _MAX_NODES, 'network shells')
        rings, total = [], 0
        for group in groups:
            ring = _bounded(group, _MAX_NODES-total, 'shell members')
            total += len(ring)
            rings.append(ring)
        options['shells'] = rings
    custom = isinstance(layout, Mapping)
    labels, edges, points = native(list(names), list(pairs), 'circular' if custom else layout, **options)
    if custom:
        if set(layout) != set(labels):
            raise ValueError('a custom layout must position every vertex exactly once')
        points = [_point(layout[label]) for label in labels]
    with np.errstate(over='ignore', invalid='ignore'):
        positions = [_point(center + scale * np.asarray(p, dtype=float)) for p in points]
    return tuple(labels), tuple(tuple(edge) for edge in edges), positions


def _follow_graph(graph):
    # No closure over an original owner: copied/updater-driven graphs refer
    # exclusively to their own remapped native groups.
    graph.refresh_edges()


def _topology_edit(method):
    def animate(graph, *args, **kwargs):
        return NetworkTopologyAnimation._from_edit(graph, method.__name__, args, kwargs)
    method._override_animate = animate
    return method


def _check_editable(graph):
    if any(vars(member).get('_is_animating', False) for member in graph.get_family()):
        raise RuntimeError('finish the graph animation before editing its topology')


def _restore_graph_edit(error, setter, previous):
    try:
        setter(previous)
    except BaseException as cleanup:
        BaseException.add_note(error, 'network edit rollback also failed: ' + type(cleanup).__name__)


def _edge(a, b, coordinates, style, radius):
    if a != b:
        return m.Line(coordinates[a], coordinates[b], buff=0, **style)
    result = m.Circle(radius=radius, **style)
    result.move_to(coordinates[a] + np.array([0, radius, 0]))
    result.add(m.VectorizedPoint(coordinates[a]))
    return result


def _animation_binding(graph):
    if not isinstance(graph, NetworkGraph):
        raise TypeError('network animation requires a NetworkGraph')
    graph._check_structure()
    return (graph.node_names, graph.edge_pairs, graph._label_names,
            tuple(graph.submobjects), tuple(graph._vertex_group),
            tuple(graph._edge_group), tuple(graph._label_group))


def _check_animation_binding(graph, binding):
    if _animation_binding(graph) != binding:
        raise RuntimeError('network topology changed after animation construction')


def _positive(value, name):
    value = float(value)
    if not math.isfinite(value) or value <= 0:
        raise ValueError(name + ' must be finite and positive')
    return value


def _animation_options(run_time, options):
    options = dict(options)
    if run_time is not None:
        options['run_time'] = _positive(run_time, 'network animation run_time')
    elif options.get('run_time_frames') is None:
        options['run_time'] = 2.0
    options.setdefault('lag_ratio', 1.0)
    return options


class NetworkGraph(m.VGroup):
    """String-labeled undirected graph with live edges and native layouts.

    Vertices supplied explicitly come first; edge-only endpoints follow in
    first-appearance order. Duplicate undirected edges coalesce. Self-loops
    draw as native circles. ``vertices``, ``edges`` and ``labels`` are fresh
    mappings to owned scene objects, not a separate mutable graph database.
    """
    def __init__(self, vertices=(), edges=(), *, layout='spring', layout_scale=2.0,
                 center=(0, 0, 0), layout_config=None, labels=False,
                 vertex_config=None, edge_config=None, label_config=None, **kwargs):
        names, pairs = _inputs(vertices, edges)
        names, pairs, positions = _layout(names, pairs, layout, layout_scale, center, layout_config or {})
        vertex_style = dict(radius=.12, color=m.BLUE_D)
        vertex_style.update(vertex_config or {})
        radius = float(vertex_style['radius'])
        if not math.isfinite(radius) or radius <= 0:
            raise ValueError('network vertex radius must be finite and positive')
        vertex_style['radius'] = radius
        edge_style = dict(stroke_color=m.GREY_B, stroke_width=2.5)
        edge_style.update(edge_config or {})
        if edge_style.get('buff', 0) != 0 or edge_style.get('path_arc', 0) != 0:
            raise ValueError('network edges are straight center-to-center connectors')
        edge_style.pop('buff', None)
        edge_style.pop('path_arc', None)
        label_style = dict(font_size=16, color=m.WHITE)
        label_style.update(label_config or {})
        if not isinstance(labels, (bool, Mapping)):
            raise TypeError('labels must be a boolean or a vertex-to-text mapping')
        if isinstance(labels, Mapping) and not set(labels).issubset(names):
            raise ValueError('a label names an unknown vertex')
        dots = [m.Dot(point, **vertex_style) for point in positions]
        coordinates = dict(zip(names, positions))
        lines = [_edge(a, b, coordinates, edge_style, 2 * radius) for a, b in pairs]
        texts, label_names = [], []
        for name, point in zip(names, positions):
            text = name if labels is True else labels.get(name) if isinstance(labels, Mapping) else None
            if text is not None:
                if not isinstance(text, str):
                    raise TypeError('vertex labels must be plain strings')
                texts.append(m.Text(text, **label_style).move_to(point))
                label_names.append(name)
        self._node_names, self._edge_pairs = names, pairs
        self._label_names = tuple(label_names)
        self._vertex_config, self._edge_config, self._label_config = vertex_style, edge_style, label_style
        self._label_policy = dict(labels) if isinstance(labels, Mapping) else labels
        self._edge_group, self._vertex_group, self._label_group = m.VGroup(*lines), m.VGroup(*dots), m.VGroup(*texts)
        super().__init__(self._edge_group, self._vertex_group, self._label_group, **kwargs)
        self.add_updater(_follow_graph, call=False)

    @property
    def node_names(self):
        return self._node_names

    @property
    def edge_pairs(self):
        return self._edge_pairs

    @property
    def vertices(self):
        return dict(zip(self._node_names, self._vertex_group.submobjects))

    @property
    def edges(self):
        return dict(zip(self._edge_pairs, self._edge_group.submobjects))

    @property
    def labels(self):
        return dict(zip(self._label_names, self._label_group.submobjects))

    def get_edge(self, a, b):
        edges = self.edges
        return edges[(a, b)] if (a, b) in edges else edges[(b, a)]

    def _check_structure(self):
        if (len(self._vertex_group) != len(self._node_names)
                or len(self._edge_group) != len(self._edge_pairs)
                or len(self._label_group) != len(self._label_names)):
            raise RuntimeError('network-owned groups were structurally changed')

    def refresh_edges(self):
        """Follow current vertex positions without changing topology or time."""
        self._check_structure()
        positions = {name: _point(dot.get_center()) for name, dot in self.vertices.items()}
        for (a, b), edge in self.edges.items():
            if a == b:
                edge.shift(positions[a] - edge.submobjects[0].get_center())
            else:
                edge.set_points_as_corners([positions[a], positions[b]])
        for name, label in self.labels.items():
            label.move_to(positions[name])
        return self

    def get_layout(self):
        """Return detached world-coordinate positions from the live vertices."""
        return {name: np.array(dot.get_center(), copy=True) for name, dot in self.vertices.items()}

    @_topology_edit
    def set_graph(self, vertices=(), edges=(), *, positions=None):
        """Replace connectivity while preserving all surviving visual objects.

        New vertices default to the origin unless positioned explicitly. Old
        vertices retain their live geometry and styles. The constructor's label
        policy and style dictionaries apply only to newly constructed members.
        This is a discrete edit, refused during an animation of this family.
        """
        marker = id(self)
        if marker in _EDITING:
            raise RuntimeError('network topology editing cannot reenter itself')
        _EDITING.add(marker)
        try:
            _check_editable(self)
            before = _animation_binding(self)
            names, pairs = _inputs(vertices, edges)
            names, pairs, _ = _layout(names, pairs, 'circular', 1, (0, 0, 0), {})
            supplied = {} if positions is None else positions
            if not isinstance(supplied, Mapping) or not set(supplied).issubset(names):
                raise ValueError('positions must map vertices in the replacement graph')
            supplied = {name: _point(point) for name, point in supplied.items()}
            old_vertices, old_edges, old_labels = self.vertices, self.edges, self.labels
            coordinates = {name: supplied.get(name, _point(old_vertices[name].get_center())
                           if name in old_vertices else np.zeros(3)) for name in names}
            dots = [old_vertices[name] if name in old_vertices else
                    m.Dot(coordinates[name], **self._vertex_config) for name in names]
            lines = []
            for a, b in pairs:
                old = old_edges.get((a, b), old_edges.get((b, a)))
                lines.append(old if old is not None else
                             _edge(a, b, coordinates, self._edge_config, 2*self._vertex_config['radius']))
            texts, label_names = [], []
            for name in names:
                text = name if self._label_policy is True else self._label_policy.get(name) \
                    if isinstance(self._label_policy, Mapping) else None
                if text is not None:
                    texts.append(old_labels[name] if name in old_labels else
                                 m.Text(text, **self._label_config).move_to(coordinates[name]))
                    label_names.append(name)
            if _animation_binding(self) != before:
                raise RuntimeError('network changed during topology preparation')
            _check_editable(self)
            groups = ((self._edge_group, lines), (self._vertex_group, dots),
                      (self._label_group, texts))
            old_catalogs = self._node_names, self._edge_pairs, self._label_names
            attempted, geometry = [], []
            geometry_started = False
            try:
                for group, children in groups:
                    original = list(group.submobjects)
                    if original != children:
                        # Include the current writer: a native or authored
                        # setter may raise after changing part of its family.
                        attempted.append((group, original))
                        group.set_submobjects(children)
                self._node_names, self._edge_pairs, self._label_names = names, pairs, tuple(label_names)
                # Only surviving visuals can require restoration. New objects
                # disappear with the replacement groups. The normal edge/label
                # refresh may move their descendants, including shared ones.
                old_ids = {id(obj) for obj in (*old_edges.values(), *old_labels.values())}
                roots = itertools.chain((old_vertices[name] for name in supplied if name in old_vertices),
                                        (obj for obj in itertools.chain(lines, texts) if id(obj) in old_ids))
                seen = set()
                for root in roots:
                    for member in root.get_family():
                        if id(member) not in seen:
                            seen.add(id(member))
                            geometry.append((member, member.data.copy()))
                current_vertices = self.vertices
                geometry_started = True
                for name, point in supplied.items():
                    current_vertices[name].move_to(point)
                self.refresh_edges()
            except BaseException as error:
                self._node_names, self._edge_pairs, self._label_names = old_catalogs
                if geometry_started:
                    for member, records in reversed(geometry):
                        _restore_graph_edit(error, member.set_data, records)
                for group, original in reversed(attempted):
                    _restore_graph_edit(error, group.set_submobjects, original)
                raise
        finally:
            _EDITING.discard(marker)
        return self

    @_topology_edit
    def add_edges(self, *edges, positions=None):
        """Add edges and infer any new endpoints, retaining existing members."""
        added = _bounded(edges, _MAX_EDGES, 'network edges')
        return self.set_graph(self._node_names, itertools.chain(self._edge_pairs, added), positions=positions)

    @_topology_edit
    def remove_vertices(self, *vertices):
        """Remove the named vertices, their labels and every incident edge."""
        removed = set(_bounded(vertices, _MAX_NODES, 'network vertices'))
        if not removed.issubset(self._node_names):
            raise ValueError('cannot remove an unknown vertex')
        return self.set_graph([name for name in self._node_names if name not in removed],
                              [pair for pair in self._edge_pairs if not removed.intersection(pair)])

    @_topology_edit
    def remove_edges(self, *edges):
        """Remove undirected edges in either orientation without dropping vertices."""
        _, pairs = _inputs((), edges)
        removed = {frozenset(pair) for pair in pairs}
        if not removed.issubset(frozenset(pair) for pair in self._edge_pairs):
            raise ValueError('cannot remove an unknown edge')
        return self.set_graph(self._node_names,
                              [pair for pair in self._edge_pairs if frozenset(pair) not in removed])

    def set_vertex_positions(self, positions):
        """Move a subset of vertices, validating every position before writing."""
        self._check_structure()
        if not isinstance(positions, Mapping):
            raise TypeError('vertex positions must be a mapping')
        vertices = self.vertices
        if not set(positions).issubset(vertices):
            raise ValueError('a position names an unknown vertex')
        prepared = [(vertices[name], _point(point)) for name, point in positions.items()]
        for dot, point in prepared:
            dot.move_to(point)
        return self.refresh_edges()

    def change_layout(self, layout='spring', *, layout_scale=2.0, center=(0, 0, 0), **layout_config):
        """Apply a named native layout or a full custom coordinate mapping.

        Targets are world coordinates. Scale/center apply to the new layout,
        not to earlier geometric transforms of the displayed graph.
        """
        self._check_structure()
        names, pairs, positions = _layout(self._node_names, self._edge_pairs, layout,
                                          layout_scale, center, layout_config)
        if names != self._node_names or pairs != self._edge_pairs:
            raise RuntimeError('native layout changed the graph topology')
        return self.set_vertex_positions(dict(zip(names, positions)))

    def animate_layout(self, layout='spring', *, layout_scale=2.0, center=(0, 0, 0),
                       layout_config=None, **animation_config):
        """Animate to fixed coordinates using the live appearance at begin.

        Resolve the destination now, then copy the current vertex shapes,
        labels and styles when the animation actually begins. A queued layout
        therefore preserves changes made by a preceding animation.
        """
        binding = _animation_binding(self)
        names, pairs, positions = _layout(self._node_names, self._edge_pairs, layout,
                                          layout_scale, center, layout_config or {})
        if names != self._node_names or pairs != self._edge_pairs:
            raise RuntimeError('native layout changed the graph topology')
        _check_animation_binding(self, binding)
        return NetworkLayoutAnimation(self, dict(zip(names, positions)), **animation_config)

    def animate_graph(self, vertices=(), edges=(), *, positions=None, **animation_config):
        """Animate a replacement graph, matching vertices by name and edges by endpoints."""
        return NetworkTopologyAnimation(self, vertices, edges, positions=positions,
                                        **animation_config)

    def animate_traversal(self, root, *, order='breadth_first', **animation_config):
        """Highlight reachable vertices in the native BFS or DFS visit order."""
        return TraverseGraph(self, root, order=order, **animation_config)

    def animate_flow(self, steps, **animation_config):
        """Pulse along directed ``(source, destination, weight)`` edge visits."""
        return FlowAlongEdges(self, steps, **animation_config)



def _network_visuals(graph):
    visuals = {('vertex', name): dot for name, dot in graph.vertices.items()}
    visuals.update({('edge', *sorted(pair)): edge for pair, edge in graph.edges.items()})
    visuals.update({('label', name): label for name, label in graph.labels.items()})
    return visuals


def _exclusive_family(visuals, selected):
    """Change shared annotations only when every graph owner is changing."""
    shared = {id(member) for key, root in visuals.items() if key not in selected
              for member in root.get_family()}
    seen = set(shared)
    for key, root in visuals.items():
        if key in selected:
            for member in root.get_family():
                if id(member) not in seen:
                    seen.add(id(member))
                    yield member


class NetworkTopologyAnimation(m.Transform):
    """Crossfade added/removed graph elements, moving persistent vertices on Transform paths."""

    def __init__(self, graph, vertices=(), edges=(), *, positions=None, **kwargs):
        self._prepare_edit(graph, 'set_graph', (vertices, edges), {'positions': positions})
        super().__init__(graph, None, **kwargs)

    @classmethod
    def _from_edit(cls, graph, method, args, kwargs):
        obj = object.__new__(cls)
        obj._prepare_edit(graph, method, args, kwargs)
        m.Transform.__init__(obj, graph, None)
        return obj

    def _prepare_edit(self, graph, method, args, kwargs):
        self._binding = _animation_binding(graph)
        trial = graph.copy()
        kwargs = dict(kwargs)
        supplied = kwargs.get('positions')
        if supplied is not None:
            if not isinstance(supplied, Mapping):
                raise TypeError('positions must map vertex names to coordinates')
            if len(supplied) > _MAX_NODES:
                raise ValueError('network positions exceed the vertex budget')
            supplied = kwargs['positions'] = {name: _point(point) for name, point in supplied.items()}
        # Validate through the same discrete operation, consume one-shot inputs once,
        # and keep only the resulting topology and explicitly requested coordinates.
        getattr(trial, method)(*args, **kwargs)
        _check_animation_binding(graph, self._binding)
        self._destination = (trial.node_names, trial.edge_pairs)
        self._positions = {} if supplied is None else supplied
        self._original = None

    def begin(self):
        if self._original is not None:
            self.abort()
        graph = self.mobject
        _check_animation_binding(graph, self._binding)
        _check_editable(graph)
        nodes, edges = self._destination
        old_visuals = _network_visuals(graph)
        old_edge_keys = {frozenset(pair) for pair in graph.edge_pairs}
        new_nodes = tuple(name for name in nodes if ('vertex', name) not in old_visuals)
        new_edges = tuple(pair for pair in edges if frozenset(pair) not in old_edge_keys)
        # Keep the original handles and draw order throughout interpolation.
        groups = (graph._edge_group, graph._vertex_group, graph._label_group)
        self._original = (graph.node_names, graph.edge_pairs, graph._label_names,
                          tuple((group, tuple(group.submobjects)) for group in groups),
                          tuple((member, member.data.copy()) for member in graph.get_family()))
        self._retired = ()
        try:
            graph.set_graph((*graph.node_names, *new_nodes), (*graph.edge_pairs, *new_edges),
                            positions={name: self._positions[name] for name in new_nodes
                                       if name in self._positions})
            target = graph.copy()
            target.set_vertex_positions(self._positions)
            current, destination = _network_visuals(graph), _network_visuals(target)
            node_set = set(nodes)
            kept = {('vertex', name) for name in nodes}
            kept.update(('label', name) for name in graph._label_names if name in node_set)
            kept.update(('edge', *sorted(pair)) for pair in edges)
            added, removed = current.keys() - old_visuals.keys(), current.keys() - kept
            self._retired = {id(member) for member in _exclusive_family(current, removed)}
            for member in _exclusive_family(current, added):
                member.set_opacity(0, recurse=False)
            for member in _exclusive_family(destination, removed):
                member.set_opacity(0, recurse=False)
            self.target_mobject = target
            return super().begin()
        except BaseException as error:
            self._recover(error)
            raise

    def interpolate_mobject(self, alpha):
        self._at_start = self._at_end = True
        try:
            super().interpolate_mobject(alpha)
            self.mobject.refresh_edges()
        except BaseException as error:
            self._recover(error)
            raise

    def interpolate_submobject(self, submobject, start, target, alpha):
        self._at_start &= alpha <= 0
        self._at_end &= alpha >= 1
        return super().interpolate_submobject(submobject, start, target, alpha)

    def finish(self):
        if self._original is None:
            return
        try:
            super().finish()
            if self._at_end:
                self.mobject.set_graph(*self._destination)
                # A removed handle remains a normal independently usable visual.
                for member, data in self._original[-1]:
                    if id(member) in self._retired:
                        member.set_data(data)
            elif self._at_start:
                self._restore_source()
            # A partial endpoint keeps the visible union and its live connectors.
            self._original = None
        except BaseException as error:
            self._recover(error)
            raise

    def clean_up_from_scene(self, scene):
        if self.replace_mobject_with_target_in_scene:
            self.target_mobject = self.mobject.copy()
        return super().clean_up_from_scene(scene)

    def _restore_source(self):
        nodes, edges, labels, groups, records = self._original
        graph = self.mobject
        for group, members in groups:
            group.set_submobjects(list(members))
        graph._node_names, graph._edge_pairs, graph._label_names = nodes, edges, labels
        for member, data in records:
            member.set_data(data)

    def abort(self):
        if self._original is None:
            return
        try:
            super().abort()
        finally:
            self._restore_source()
            self._original = None

    def _recover(self, error):
        try:
            self.abort()
        except BaseException as cleanup:
            BaseException.add_note(error, 'network animation rollback also failed: ' + type(cleanup).__name__)


class NetworkLayoutAnimation(m.Transform):
    """The normal Transform lifecycle, plus post-interpolation edge geometry.

    An explicit target graph supplies Transform's usual target geometry and
    style. A mapping supplies only destination coordinates, as used by
    :meth:`NetworkGraph.animate_layout`: each begin copies the live graph and
    moves those copies, preserving the current geometry and appearance.
    """
    def __init__(self, graph, target, **kwargs):
        self._binding = _animation_binding(graph)
        self._target_binding = None
        self._layout_positions = None
        if isinstance(target, NetworkGraph):
            if (graph.node_names != target.node_names or graph.edge_pairs != target.edge_pairs
                    or graph._label_names != target._label_names):
                raise ValueError('layout animation requires the same ordered graph topology')
            self._target_binding = _animation_binding(target)
        elif isinstance(target, Mapping):
            names = _bounded(target, _MAX_NODES, 'network layout vertices')
            if set(names) != set(graph.node_names):
                raise ValueError('a layout animation must position every vertex exactly once')
            self._layout_positions = {name: _point(target[name]) for name in graph.node_names}
            _check_animation_binding(graph, self._binding)
            target = None
        else:
            raise TypeError('network layout target must be a NetworkGraph or coordinate mapping')
        super().__init__(graph, target, **kwargs)

    def begin(self):
        _check_animation_binding(self.mobject, self._binding)
        if self._target_binding is not None:
            _check_animation_binding(self.target_mobject, self._target_binding)
        return super().begin()

    def create_target(self):
        _check_animation_binding(self.mobject, self._binding)
        if self._layout_positions is None:
            target = super().create_target()
            _check_animation_binding(target, self._target_binding)
            return target
        target = self.mobject.copy()
        target.set_vertex_positions(self._layout_positions)
        _check_animation_binding(self.mobject, self._binding)
        return target

    def interpolate_mobject(self, alpha):
        super().interpolate_mobject(alpha)
        self.mobject.refresh_edges()


class TraverseGraph(m.AnimationGroup):
    """Highlight reachable vertices in native insertion-ordered BFS or DFS.

    ``visit_order`` exposes the native schedule. Each visited vertex retains
    the highlight after its interval; disconnected vertices and edges retain
    their styles. The ordinary group clock, easing, exact-frame duration and
    authored lifecycle hooks apply. Geometry is sampled by FadeToColor at
    begin, so moving the graph after construction does not undo that motion.
    """
    def __init__(self, graph, root, *, order='breadth_first', color=m.YELLOW,
                 run_time=None, **kwargs):
        self._binding = _animation_binding(graph)
        self.graph = graph
        self.visit_order = tuple(m._network_graph_traversal(
            list(graph.node_names), list(graph.edge_pairs), root, order))
        vertices = graph.vertices
        children = [m.FadeToColor(vertices[name], color, suspend_mobject_updating=True)
                    for name in self.visit_order]
        super().__init__(*children, group=graph, **_animation_options(run_time, kwargs))

    def begin(self):
        _check_animation_binding(self.graph, self._binding)
        return super().begin()


class FlowAlongEdges(m.AnimationGroup):
    """Directed weighted pulses over existing edges without changing the graph.

    ``steps`` contains ``(source, destination, positive_weight)`` triples.
    Native normalization allocates proportional durations without summing
    overflowing raw weights. Reversed edges, repeats and self-loops work.
    Live edge paths and rendering uniforms are frozen at begin. The temporary
    ``pulses`` are removed at cleanup; graph geometry, styles and membership
    remain intact. ``durations`` exposes the normalized native intervals.
    """
    def __init__(self, graph, steps, *, color=m.YELLOW, stroke_width=5.0,
                 time_width=.25, run_time=None, **kwargs):
        self._binding = _animation_binding(graph)
        prepared = []
        for step in _bounded(steps, _MAX_EDGES, 'network flow steps'):
            row = _bounded(step, 3, 'network flow step')
            if len(row) != 3:
                raise ValueError('a network flow step requires source, destination and weight')
            prepared.append(tuple(row))
        self.durations = tuple(m._network_graph_flow_durations(
            list(graph.node_names), list(graph.edge_pairs), prepared))
        self.stroke_width = _positive(stroke_width, 'network flow stroke_width')
        if self.stroke_width > np.finfo(np.float32).max:
            raise ValueError('network flow stroke_width must be f32-representable')
        self.time_width = _positive(time_width, 'network flow time_width')
        self.graph = graph
        self.color = color
        edges = graph.edges
        self._sources = tuple((graph.get_edge(a, b), (a, b) not in edges)
                              for a, b, _ in prepared)
        self.pulses = tuple(m.VMobject() for _ in prepared)
        # Validate appearance on detached overlays before publishing any scene
        # mutation. The source graph is never a target of these animations.
        for pulse in self.pulses:
            pulse.set_fill(opacity=0).set_stroke(color, self.stroke_width, opacity=1)
        children = [m.AnimationGroup(
            m.ShowPassingFlash(pulse, time_width=self.time_width,
                               rate_func=m.linear, remover=False),
            m.VFadeIn(pulse, rate_func=m.there_and_back),
            group=pulse, run_time=duration,
        ) for pulse, duration in zip(self.pulses, self.durations)]
        super().__init__(*children, group=m.VGroup(*self.pulses),
                         **_animation_options(run_time, kwargs))

    def begin(self):
        _check_animation_binding(self.graph, self._binding)
        scene = getattr(self, '_composition_scene', None)
        if scene is None and self.mobject._is_bound():
            scene = self.mobject._scene
        if self.graph._is_bound() and scene is not None and self.graph._scene is not scene:
            raise RuntimeError('network flow and its graph must belong to the same scene')
        sources = [(np.array(edge.get_points(), copy=True),
                    copy.deepcopy(dict(edge.uniforms)), reverse)
                   for edge, reverse in self._sources]
        for pulse, (points, uniforms, reverse) in zip(self.pulses, sources):
            pulse.set_points(points)
            if reverse:
                pulse.reverse_points()
            pulse.uniforms.update(uniforms)
            pulse.set_fill(opacity=0).set_stroke(self.color, self.stroke_width, opacity=1)
        return super().begin()

    def clean_up_from_scene(self, scene):
        super().clean_up_from_scene(scene)
        scene.remove(self.mobject)

    def abort(self):
        try:
            return super().abort()
        finally:
            # A failing authored hook may interrupt a pulse between samples.
            # Release the shared lifecycle first, then leave no visible trace.
            for pulse in self.pulses:
                pulse.set_opacity(0)
            if self.mobject._is_bound():
                self.mobject._scene.remove(self.mobject)
