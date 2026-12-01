"""Coordinate-aware calculus visuals over existing native path operations.

Python owns graph queries and coordinate dispatch. Chisel and Marionette own
curve construction, clipping, record buffers, placement and rendered geometry.
"""
from __future__ import annotations

import copy
import itertools
import math

from fmn_python.graphing import _MAX_RECORDS, _MAX_SAMPLES, _bind_method, _finite


def _riemann_grid(values, default_step):
    """Bound the request before evaluating authored functions or allocating paths."""
    values = tuple(itertools.islice(iter(values), 4))
    if len(values) not in (2, 3):
        raise ValueError("Riemann x_range requires two or three values")
    start, stop = (_finite(value, "Riemann range endpoint") for value in values[:2])
    step = _finite(values[2] if len(values) == 3 else default_step, "Riemann dx")
    if stop < start or step <= 0:
        raise ValueError("Riemann range must not decrease and dx must be positive")
    if start == stop:
        return ()
    ratio = (stop - start) / step
    if not math.isfinite(ratio) or ratio > _MAX_SAMPLES:
        raise ValueError("Riemann rectangles exceed their 65536-item budget")
    # An exact number of steps may round one ulp above an integer. Do not add
    # an almost-zero last rectangle, but always retain the authored endpoint.
    count = max(1, math.ceil(math.nextafter(ratio, -math.inf)))
    boundaries = [start + index * step for index in range(count)] + [stop]
    if any(right <= left for left, right in zip(boundaries, boundaries[1:])):
        raise ValueError("Riemann dx is too small to advance the range")
    return tuple(zip(boundaries, boundaries[1:]))


def install_graph_calculus(native):
    g = vars(native)
    if g.get("_FMN_GRAPH_CALCULUS_INSTALLED"):
        return
    Coordinates, np = g["CoordinateSystem"], g["_np"]

    def point(value):
        result = np.asarray(value)
        if (result.shape != (3,) or result.dtype.kind not in "biuf"
                or not np.isfinite(result).all()
                or np.any(np.abs(result) > np.finfo(np.float32).max)):
            raise ValueError("calculus geometry requires three finite float32-representable coordinates")
        return result.astype(float, copy=True)

    def get_riemann_rectangles(
        self, graph, x_range=None, dx=None, input_sample_type="left",
        stroke_width=1, stroke_color=g["BLACK"], fill_opacity=1,
        colors=(g["BLUE"], g["GREEN"]), negative_color=g["RED"],
        stroke_background=True, show_signed_area=True,
    ):
        if input_sample_type not in ("left", "right", "center"):
            raise ValueError("input_sample_type must be 'left', 'right', or 'center'")
        step = self.x_range[2] if dx is None else dx
        grid = _riemann_grid(self.x_range[:2] if x_range is None else x_range, step)
        width = _finite(stroke_width, "Riemann stroke_width")
        opacity = _finite(fill_opacity, "Riemann fill_opacity")
        if not 0 <= width <= np.finfo(np.float32).max or not 0 <= opacity <= 1:
            raise ValueError("Riemann stroke_width must be nonnegative and fill_opacity in [0,1]")
        # The pinned Reference's default gradient is (BLUE, GREEN).
        palette = tuple(itertools.islice(
            iter(colors),
            _MAX_SAMPLES + 1))
        if not palette or len(palette) > _MAX_SAMPLES:
            raise ValueError("Riemann colors must be a nonempty bounded iterable")
        # Validate colors before any graph callback; keep the actual palette
        # for the existing linear-light native style/gradient owner.
        for color in (*palette, stroke_color, negative_color):
            rgba = np.asarray(g["color_to_rgb"](color))
            if not np.isfinite(rgba).all():
                raise ValueError("Riemann colors must be finite")

        rectangles = []
        for left, right in grid:
            sample = (left if input_sample_type == "left" else right
                      if input_sample_type == "right" else left + (right - left) / 2)
            queried = self.i2gp(sample, graph)
            if queried is None:
                raise ValueError("Riemann sample lies outside the graph or in a discontinuity")
            coordinates = np.asarray(self.p2c(point(queried)))
            if (coordinates.ndim != 1 or len(coordinates) < 2
                    or coordinates.dtype.kind not in "biuf" or not np.isfinite(coordinates).all()):
                raise ValueError("Riemann graph inverse coordinates must contain finite x and y")
            # Exact baseline queries stay zero even when the inverse of a
            # rotated chart has a small floating-point residual at y=0.
            height = (0. if np.array_equal(queried, self.c2p(sample, 0))
                      else float(coordinates[1]))
            corners = [point(self.c2p(x, y)) for x, y in (
                (left, 0), (right, 0), (right, height), (left, height), (left, 0))]
            # Preserve Rectangle identity, but build its path in the axes'
            # chart, not a screen-aligned bounding box. Chisel still owns
            # corner conversion, records, placement and rasterization.
            rectangle = g["Rectangle"]()
            rectangle.set_points_as_corners(corners)
            rectangle.positive = height >= 0
            rectangles.append(rectangle)
        result = g["VGroup"](*rectangles)
        result.set_submobject_colors_by_gradient(*palette)
        result.set_style(stroke_width=width, stroke_color=stroke_color,
                         fill_opacity=opacity, stroke_behind=stroke_background)
        if show_signed_area:
            for rectangle in rectangles:
                if not rectangle.positive:
                    rectangle.set_fill(negative_color)
        return result

    _bind_method(Coordinates, "get_riemann_rectangles", get_riemann_rectangles)
    _install_graph_areas(g, point)
    _install_graph_differentials(g, point)
    g["_FMN_GRAPH_CALCULUS_INSTALLED"] = True


def _install_graph_areas(g, point):
    Coordinates, VMobject, np = g["CoordinateSystem"], g["VMobject"], g["_np"]

    def coordinate(axes, p):
        coords = np.asarray(axes.p2c(p.copy()))
        if (coords.ndim != 1 or len(coords) < 2 or coords.dtype.kind not in "biuf"
                or not np.isfinite(coords).all()):
            raise ValueError("graph area inverse coordinates must contain finite x and y")
        return float(coords[0])

    def parameter(axes, path, xs, index, x):
        """Invert data x, using the shipped evaluator rather than another curve kernel."""
        start, stop = xs[2 * index], xs[2 * index + 2]
        if x <= start:
            return 0.
        if x >= stop:
            return 1.
        curve = g["bezier"](path[2 * index:2 * index + 3])
        low, high = 0., 1.
        best, error = 0., abs(start - x)
        for _ in range(64):
            middle = (low + high) / 2
            if middle == low or middle == high:
                break
            value = coordinate(axes, curve(middle))
            if abs(value - x) < error:
                best, error = middle, abs(value - x)
            if value == x:
                return middle
            if value < x:
                low = middle
            else:
                high = middle
        if error > 8 * np.finfo(np.float32).eps * max(1., abs(x), abs(start), abs(stop)):
            raise ValueError("graph area boundary could not be resolved within float32 precision")
        return best

    def get_area_under_graph(self, graph, x_range=None, fill_color=g["BLUE"], fill_opacity=.5):
        if not isinstance(graph, VMobject):
            raise TypeError("get_area_under_graph requires a VMobject graph")
        bounds = None
        if x_range is not None:
            values = tuple(itertools.islice(iter(x_range), 3))
            if len(values) != 2:
                raise ValueError("graph area x_range requires exactly two endpoints")
            bounds = tuple(_finite(value, "graph area endpoint") for value in values)
            if bounds[1] < bounds[0]:
                raise ValueError("graph area x_range must not decrease")
        opacity = _finite(fill_opacity, "graph area fill_opacity")
        if not 0 <= opacity <= 1:
            raise ValueError("graph area fill_opacity must be in [0,1]")
        color = fill_color
        if not np.isfinite(np.asarray(g["color_to_rgb"](color))).all():
            raise ValueError("graph area fill_color must be finite")
        size = graph.get_num_points()
        if size > _MAX_RECORDS or size < 0 or (size and size % 2 != 1):
            raise ValueError("graph area requires a bounded shared-anchor path")
        points = np.asarray(graph.get_points())
        if (points.shape != (size, 3) or points.dtype.kind not in "biuf"
                or not np.isfinite(points).all()
                or np.any(np.abs(points) > np.finfo(np.float32).max)):
            raise ValueError("graph area requires finite real path coordinates")
        # Freeze the current drawn geometry, not an analytic function which
        # may have changed since the last scene tick. No graph updater or
        # function is run, and no source live view is written or resized.
        points = points.astype(float, copy=True)
        result = VMobject()
        result.uniforms.update(copy.deepcopy(dict(graph.uniforms)))
        paths = VMobject.get_subpaths_from_points(result, points)
        total = 0
        for path in paths:
            if len(path) < 3 or (bounds is not None and bounds[0] == bounds[1]):
                continue
            xs = np.array([coordinate(self, p) for p in path])
            if xs[0] > xs[-1]:
                path, xs = path[::-1].copy(), xs[::-1].copy()
            tolerance = 8 * np.finfo(np.float32).eps * max(1., float(np.max(np.abs(xs))))
            # For the affine axes chart, monotone quadratic control x values
            # certify a function graph. Refuse foldbacks rather than silently
            # choosing a branch and painting invented area.
            ordered = np.maximum.accumulate(xs)
            if np.any(xs < ordered - tolerance):
                raise ValueError("graph area requires x-monotone subpaths; the path folds back")
            xs = ordered
            left = xs[0] if bounds is None else max(xs[0], bounds[0])
            right = xs[-1] if bounds is None else min(xs[-1], bounds[1])
            if right <= left:
                continue
            anchors, curves = xs[::2], len(path) // 2
            first = min(curves - 1, max(0, int(np.searchsorted(anchors, left, side="right")) - 1))
            last = min(curves - 1, max(0, int(np.searchsorted(anchors, right, side="left")) - 1))
            a = parameter(self, path, xs, first, left)
            b = parameter(self, path, xs, last, right)
            # The native partial-reveal owner clips exact quadratic handles.
            # Compact only its collapsed flanks; never resample the curve.
            total += 2 * (last - first + 1) + 7 + (2 if total else 0)
            if total > _MAX_RECORDS:
                raise ValueError("graph area exceeds its native path record budget")
            source = VMobject().set_points(path)
            part = VMobject().pointwise_become_partial(source, (first + a) / curves, (last + b) / curves)
            part.set_points(part.get_points()[2 * first:2 * last + 3].copy())
            part.add_line_to(point(self.c2p(right, 0)))
            part.add_line_to(point(self.c2p(left, 0)))
            part.close_path()
            # Close each continuous component independently at the baseline.
            # A native null-curve join must not turn a pole into a filled bridge.
            result.add_subpath(part.get_points())
        result.match_style(graph, recurse=False)
        result.set_stroke(width=0)
        result.set_fill(color, opacity)
        return result

    _bind_method(Coordinates, "get_area_under_graph", get_area_under_graph)

def _install_graph_differentials(g, point):
    Coordinates, Axes, Line, np = g["CoordinateSystem"], g["Axes"], g["Line"], g["_np"]
    colors = g["YELLOW"], g["GREEN"], g["RED"]
    original_tangent = Coordinates.get_tangent_line
    stock_query = Coordinates.input_to_graph_point
    stock_forward, stock_abbreviation = Axes.coords_to_point, Axes.c2p

    def length_in_world(value):
        value = _finite(value, "graph line length")
        if not 0 < value <= np.finfo(np.float32).max:
            raise ValueError("graph line length must be positive and fit finite float32 geometry")
        return value

    def samples(axes, x, graph, dx, *, corner=False):
        x, dx = _finite(x, "graph x"), _finite(dx, "graph dx")
        next_x = x + dx
        if next_x == x or not math.isfinite(next_x):
            raise ValueError("graph x + dx must be finite and differ from x")

        query = axes.input_to_graph_point
        # Only the stock analytic affine path has a known linear basis. Form
        # the finite difference before world translation on this path, so a
        # small probe still has direction on a chart far from the origin.
        if (isinstance(axes, Axes)
                and getattr(query, "__func__", None) is stock_query
                and getattr(axes.coords_to_point, "__func__", None) is stock_forward
                and getattr(axes.c2p, "__func__", None) is stock_abbreviation
                and (function := getattr(graph, "underlying_function", None)) is not None):
            y = _finite(function(x), "graph callback height")
            next_y = _finite(function(next_x), "graph callback height")
            start, end = point(axes.c2p(x, y)), point(axes.c2p(next_x, next_y))
            delta = np.zeros(3)
            for axis, terms, diff in zip(axes.axes, axes.get_all_ranges(), (next_x - x, next_y - y)):
                basis = (point(axis._get_end()) - point(axis._get_start())) / (terms[1] - terms[0])
                delta += diff * basis
            elbow = point(axes.c2p(next_x, y)) if corner else None
        else:
            p = query(x, graph)
            if p is None:
                raise ValueError("graph has no point at the first probe")
            start = point(p)
            p = query(next_x, graph)
            if p is None:
                raise ValueError("graph has no point at the second probe")
            end = point(p)
            delta = end - start
            elbow = None
            if corner:
                coords = np.asarray(axes.p2c(start.copy()))
                if (coords.ndim != 1 or coords.size < 2 or coords.dtype.kind not in "biuf"
                        or not np.isfinite(coords).all()):
                    raise ValueError("graph inverse coordinates must contain finite x and y")
                elbow = point(axes.c2p(next_x, *coords[1:]))
        return start, end, delta, elbow

    def unit(delta):
        scale = max(abs(delta))
        if scale == 0 or not np.isfinite(delta).all():
            raise ValueError("graph probes have no finite nonzero direction")
        scaled = delta / scale
        return scaled / np.linalg.norm(scaled)

    def endpoints(center, delta, length):
        half = unit(delta) * (length / 2)
        return point(center - half), point(center + half)

    def tangent_direction(self, x, graph, dx=1e-8):
        """Unit direction in world space from x toward x + dx."""
        _, _, delta, _ = samples(self, x, graph, dx)
        return unit(delta)

    def angle_of_tangent(self, x, graph, dx=1e-8):
        """Angle of the tangent projected onto world XY."""
        direction = self.tangent_direction(x, graph, dx)
        if direction[0] == 0 and direction[1] == 0:
            raise ValueError("graph tangent has no world-XY projection")
        return g["_space_angle_of_vector"](direction)

    def get_tangent_line(self, x, graph, length=5, line_func=Line):
        """Line of world length centered on the graph, including its z direction."""
        if getattr(self.angle_of_tangent, "__func__", None) is not angle_of_tangent:
            # Authored angles keep the established planar rotation protocol.
            return original_tangent(self, x, graph, length, line_func)
        length = length_in_world(length)
        factory = Line if line_func is None else line_func
        if not callable(factory):
            raise TypeError("line_func must be callable")
        direction = self.tangent_direction
        if getattr(direction, "__func__", None) is tangent_direction:
            start, _, delta, _ = samples(self, x, graph, 1e-8)
            direction = unit(delta)
        else:
            start = point(self.input_to_graph_point(x, graph))
            direction = unit(point(direction(x, graph, 1e-8)))
        half = direction * (length / 2)
        left, right = point(start - half), point(start + half)
        if factory is Line:
            return factory(left, right)
        # Styled factories historically receive canonical LEFT/RIGHT, then
        # width, rotation and placement hooks. Preserve that construction
        # (including buffers/dash geometry); add the pitch only when needed.
        line = factory(g["_LEFT"], g["_RIGHT"])
        line.set_width(length)
        dx, dy, dz = direction
        planar = math.hypot(dx, dy)
        yaw = g["_space_angle_of_vector"](direction) if planar else 0.
        line.rotate(yaw)
        if dz:
            axis = np.array([dy / planar, -dx / planar, 0.]) if planar else g["_DOWN"]
            line.rotate(math.atan2(dz, planar), axis=axis)
        line.move_to(start)
        return line

    def get_secant_line(self, x, graph, dx, length=None, line_func=Line):
        """Chord from x to x + dx, optionally extended around its midpoint."""
        if length is not None:
            length = length_in_world(length)
        factory = Line if line_func is None else line_func
        if not callable(factory):
            raise TypeError("line_func must be callable")
        start, end, delta, _ = samples(self, x, graph, dx)
        if length is not None:
            start, end = endpoints((start + end) / 2, delta, length)
        return factory(start, end)

    def get_secant_slope_group(self, x, graph, dx, secant_length=None):
        """Run, rise and secant, in chart-axis directions and painter order."""
        if secant_length is not None:
            secant_length = length_in_world(secant_length)
        start, end, delta, elbow = samples(self, x, graph, dx, corner=True)
        a, b = ((start, end) if secant_length is None
                else endpoints((start + end) / 2, delta, secant_length))
        return g["VGroup"](
            Line(start, elbow, stroke_color=colors[0], stroke_width=2),
            Line(elbow, end, stroke_color=colors[1], stroke_width=2),
            Line(a, b, stroke_color=colors[2], stroke_width=2),
        )

    for name, method in (("tangent_direction", tangent_direction), ("angle_of_tangent", angle_of_tangent),
                         ("get_tangent_line", get_tangent_line),
                         ("get_secant_line", get_secant_line), ("get_secant_slope_group", get_secant_slope_group)):
        _bind_method(Coordinates, name, method)
