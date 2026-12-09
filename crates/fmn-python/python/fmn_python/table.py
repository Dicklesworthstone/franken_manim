"""Native ruled tables for data-driven scenes, without a host pandas install.

CSV goes through Atlas/frankenpandas; literal string grids and CSV share the
same Scribe table builder. No parser, font engine or layout solver lives here.
"""
from __future__ import annotations

import itertools
import math
import operator

import manimlib as m
import numpy as np

from .copying import FamilyRefs
from .invocation import InvocationGuard

_EDITS = InvocationGuard()

_MAX_CELLS = 4096
_MAX_BYTES = 262_144


def _items(values, limit, name):
    if isinstance(values, (str, bytes)):
        raise TypeError(name + " must be an iterable, not a string")
    result = list(itertools.islice(iter(values), limit + 1))
    if len(result) > limit:
        raise ValueError(name + " exceeds the 4096-cell table budget")
    return result


def _grid(headers, rows):
    names = _items(headers, _MAX_CELLS // 2, "headers")
    if not names:
        raise ValueError("table requires at least one header")
    body = _items(rows, _MAX_CELLS // len(names) - 1, "rows")
    if not body:
        raise ValueError("table requires at least one body row")
    body = [_items(row, len(names), "row") for row in body]
    if any(len(row) != len(names) for row in body):
        raise ValueError("table rows must match the header count")
    size = 0
    for row in [names, *body]:
        for value in row:
            if not isinstance(value, str):
                raise TypeError("literal table cells must be strings; CSV performs native type inference")
            size += len(value.encode("utf-8"))
            if size > _MAX_BYTES:
                raise ValueError("table exceeds 262144 UTF-8 bytes")
    return tuple(names), tuple(tuple(row) for row in body)


def _index(value, length):
    value = operator.index(value)
    if not -length <= value < length:
        raise IndexError("table index out of range")
    return value % length


def _csv_grid(text, separator):
    if not isinstance(text, str):
        raise TypeError("table CSV must be text; read files explicitly in the host")
    if len(text.encode("utf-8")) > _MAX_BYTES:
        raise ValueError("table CSV exceeds 262144 UTF-8 bytes")
    if not isinstance(separator, str) or len(separator) != 1:
        raise ValueError("table CSV separator must be one character")
    # Refuse the same unsupported syntax on older compatible native wheels
    # too; never let fp-frame silently split a quoted delimiter.
    if '"' in text:
        raise ValueError("quoted CSV is unavailable in the pinned native frame reader; supply a literal string grid instead")
    parser = getattr(m, "_table_from_csv", None)
    if not callable(parser):
        raise m._CapabilityError("this native wheel does not provide CSV tables")
    return parser(text, separator)


def _discrete(method):
    def refuse(*args, **kwargs):
        raise m._CapabilityError("table data edits are discrete; use table.animate_data(...) for a morph")
    method._override_animate = refuse
    return method


class TableMobject(m.VGroup):
    """A native table whose cells and rules are independently animatable.

    Body indices are zero-based (negative indices are supported). A column
    may also be named when its header is unique. Returned groups contain live
    native objects, while ``headers`` and ``values`` are immutable text tuples.
    """
    def __init__(self, headers, rows, *, font_size=24, color=m.WHITE,
                 header_color=m.BLUE_B, rule_color=m.GREY_B, **kwargs):
        names, body = _grid(headers, rows)
        size = float(font_size)
        if not math.isfinite(size) or not 0 < size <= 10000:
            raise ValueError("table font_size must be finite and in (0, 10000]")
        for value in (color, header_color, rule_color):
            rgb = m.color_to_rgb(value)
            if not all(math.isfinite(v) and 0 <= v <= 1 for v in rgb):
                raise ValueError("table colors must have finite RGB components in [0,1]")
        builder = getattr(m, "_build_table", None)
        if not callable(builder):
            raise m._CapabilityError("this native wheel does not provide table construction")
        raw = m.VMobject()
        specs = builder(raw, m._native_shell_factory, list(names), [list(row) for row in body])
        m._hang_native_children(raw, specs)
        count = len(names) + len(body)
        if len(raw) != count + len(names) * (len(body) + 1):
            raise RuntimeError("native table family does not match its declared grid")
        children = tuple(raw.submobjects)
        raw.remove(*children)
        rules = m.VGroup(*children[:count])
        cells = m.VGroup(*children[count:])
        # Derive cell centers from the native rules, never recompute text
        # metrics/padding in the host. Empty cells need a real placement anchor.
        low, high = rules[0].get_corner(m.DL), rules[0].get_corner(m.UR)
        xs = [low[0], *(line.get_start()[0] for line in rules.submobjects[1 + len(body):]), high[0]]
        ys = [high[1], *(line.get_start()[1] for line in rules.submobjects[1:1 + len(body)]), low[1]]
        for index, cell in enumerate(cells):
            row, col = divmod(index, len(names))
            glyphs = tuple(cell.submobjects)
            cell.remove(*glyphs)
            cell._table_content = m.VGroup(*glyphs)
            cell._table_anchor = m.VectorizedPoint(((xs[col] + xs[col+1]) / 2,
                                                   (ys[row] + ys[row+1]) / 2, 0))
            cell.add(cell._table_content, cell._table_anchor)
        # The native outline is the placement authority, including empty cells.
        # Three invisible points retain the authored affine chart through all
        # ordinary mobject transformations, copies and scene checkpoints.
        anchors = m.VGroup(*(m.VectorizedPoint(rules[0].get_corner(d)) for d in (m.DL, m.DR, m.UL)))
        super().__init__(rules, cells, anchors, **kwargs)
        self._table_rules, self._table_cells, self._table_anchors = rules, cells, anchors
        self._table_headers, self._table_values = names, body
        self._table_layout_size = (rules[0].get_width(), rules[0].get_height())
        self._table_font_size = size
        self._table_colors = (color, header_color, rule_color)
        cells.set_color(color)
        self.get_headers().set_color(header_color)
        rules.set_stroke(rule_color)
        self.scale(size / 48, about_point=m.ORIGIN)
        # Invisible chart anchors must not determine the visible table bounds.
        self.shift(-rules[0].get_center())

    @classmethod
    def from_csv(cls, text, *, separator=",", **kwargs):
        names, body = _csv_grid(text, separator)
        return cls(names, body, **kwargs)

    @property
    def headers(self):
        return self._table_headers

    @property
    def values(self):
        return self._table_values

    @property
    def shape(self):
        return len(self.values), len(self.headers)

    def _column(self, column):
        if isinstance(column, str):
            matches = [i for i, name in enumerate(self.headers) if name == column]
            if len(matches) != 1:
                raise KeyError("table column name is missing or ambiguous: " + column)
            return matches[0]
        return _index(column, len(self.headers))

    def get_cell(self, row, column):
        cells = vars(self).get('_restore_cells', self._table_cells.submobjects)
        return cells[(_index(row, len(self.values)) + 1) * len(self.headers) + self._column(column)]

    def get_headers(self):
        cells = vars(self).get('_restore_cells', self._table_cells.submobjects)
        return m.VGroup(*cells[:len(self.headers)])

    def get_rows(self):
        return m.VGroup(*(m.VGroup(*(self.get_cell(row, col) for col in range(self.shape[1])))
                          for row in range(self.shape[0])))

    def get_columns(self):
        return m.VGroup(*(m.VGroup(*(self.get_cell(row, col) for row in range(self.shape[0])))
                          for col in range(self.shape[1])))

    def get_rules(self):
        return m.VGroup(*vars(self).get('_restore_rules', self._table_rules.submobjects))


    def _structure(self):
        rows, cols = len(self._table_values), len(self._table_headers)
        cells = vars(self).get('_restore_cells', self._table_cells.submobjects)
        rules = vars(self).get('_restore_rules', self._table_rules.submobjects)
        if (self._table_rules not in self.submobjects or self._table_cells not in self.submobjects
                or self._table_anchors not in self.submobjects
                or len(rules) != rows + cols or len(cells) != (rows + 1) * cols
                or (len(self._table_anchors) != 3 and '_restore_cells' not in vars(self))):
            raise RuntimeError("table-owned rule/cell structure was edited directly")
        if '_restore_cells' in vars(self):
            if (not set(cells).issubset(self._table_cells.submobjects)
                    or not set(rules).issubset(self._table_rules.submobjects)):
                raise RuntimeError("table restore lost its source selection")
        for cell in cells:
            if (getattr(cell, '_table_content', None) not in cell.submobjects
                    or getattr(cell, '_table_anchor', None) not in cell.submobjects):
                raise RuntimeError("table cell content/anchor was removed")

    def _stamp(self):
        self._structure()
        family = self.get_family()
        for obj in family:
            obj.get_points()  # Bake retained placement before comparing records.
        return (self.headers, self.values, self._table_layout_size,
                tuple((id(obj), id(getattr(obj, '_scene', None)),
                       tuple(id(child) for child in obj.submobjects),
                       obj.data.dtype.descr, obj.data.tobytes()) for obj in family))

    def _chart(self):
        points = [anchor.get_center() for anchor in self._table_anchors]
        width, height = self._table_layout_size
        ex, ey = (points[1] - points[0]) / width, (points[2] - points[0]) / height
        normal = np.cross(ex, ey)
        area = np.linalg.norm(normal)
        scale = np.linalg.norm(ex) * np.linalg.norm(ey)
        if (not np.isfinite(points).all() or not np.isfinite(scale) or scale == 0
                or area <= 1e-7 * scale):
            raise ValueError("table reflow requires a finite, nondegenerate affine placement")
        return points[2], np.column_stack((ex, ey, normal / area))

    def _prepare(self, headers, rows):
        if vars(self).get('_is_animating', False):
            raise RuntimeError("cannot replace table data during an active table/family animation")
        if vars(self).get('_table_data_partial', False):
            raise RuntimeError("cannot reflow an unfinished table morph; finish it or restore a checkpoint")
        if any(getattr(obj, 'locked_data_keys', ()) for obj in self.get_family()):
            raise RuntimeError("release table record locks before replacing its data")
        before = self._stamp()
        names, body = _grid(headers, rows)
        if names == self.headers and body == self.values:
            if self._stamp() != before:
                raise RuntimeError("table changed during data preparation")
            return None
        upper_left, matrix = self._chart()
        candidate = TableMobject(names, body, font_size=48,
                                 color=self._table_colors[0], header_color=self._table_colors[1],
                                 rule_color=self._table_colors[2])
        width, height = candidate._table_layout_size
        candidate.apply_matrix(matrix, about_point=m.ORIGIN)
        candidate.shift(upper_left + matrix @ np.array([width / 2, -height / 2, 0]))
        # Match surviving positional cells, not flatten-order indices: adding
        # a column must never turn an old row's first cell into its neighbor.
        old_cols = len(self.headers)
        for index, cell in enumerate(candidate._table_cells):
            row, col = divmod(index, len(names))
            if row <= len(self.values) and col < old_cols:
                cell._table_content.match_style(self._table_cells[row * old_cols + col]._table_content)
        for key, rule in candidate._rules_by_key().items():
            old = self._rules_by_key().get(key)
            if old is not None:
                rule.match_style(old)
        if self._stamp() != before or vars(self).get('_is_animating', False):
            raise RuntimeError("table changed during data preparation")
        return candidate

    def _rules_by_key(self):
        rows, cols = self.shape
        keys = [('outline', 0), *(('row', i) for i in range(rows)),
                *(('column', i) for i in range(cols - 1))]
        return dict(zip(keys, self._table_rules))

    def _publish(self, candidate):
        """Install prepared native geometry while retaining surviving owners."""
        old_cols, old_rows = len(self.headers), len(self.values)
        cells, rules = [], []
        old_rules = self._rules_by_key()
        for key, new in candidate._rules_by_key().items():
            old = old_rules.get(key)
            if old is None:
                rules.append(new)
            else:
                old.set_points(new.get_points())
                rules.append(old)
        for index, new in enumerate(candidate._table_cells):
            row, col = divmod(index, len(candidate.headers))
            if row > old_rows or col >= old_cols:
                cells.append(new)
                continue
            old = self._table_cells[row * old_cols + col]
            old_anchor = old._table_anchor.get_center()
            delta = new._table_anchor.get_center() - old_anchor
            # Cell-owned annotations follow its new center, but are not text
            # glyphs and must not be dropped when the string becomes empty.
            for annotation in tuple(old.submobjects):
                if annotation is not old._table_content and annotation is not old._table_anchor:
                    annotation.shift(delta)
            old._table_anchor.set_points(new._table_anchor.get_points())
            old._table_content.set_submobjects(tuple(new._table_content.submobjects))
            cells.append(old)
        self._table_rules.set_submobjects(rules)
        self._table_cells.set_submobjects(cells)
        for old, new in zip(self._table_anchors, candidate._table_anchors):
            old.set_points(new.get_points())
        self._table_headers, self._table_values = candidate.headers, candidate.values
        self._table_layout_size = candidate._table_layout_size
        vars(self).pop('_table_data_partial', None)
        return self

    @_discrete
    def set_data(self, rows, *, headers=None):
        """Rebuild through native layout, preserving the current upper-left anchor.

        Surviving (row, column) cells, rules, updaters and annotations retain
        their identity. New strings reflow column widths and row heights.
        Input validation and native shaping finish before live geometry changes.
        """
        with _EDITS.hold(self, message="table data replacement cannot reenter the same table"):
            candidate = self._prepare(self.headers if headers is None else headers, rows)
            if candidate is not None:
                self._publish(candidate)
        return self

    @_discrete
    def set_cell(self, row, column, value):
        row, column = _index(row, len(self.values)), self._column(column)
        rows = [list(values) for values in self.values]
        rows[row][column] = value
        return self.set_data(rows)

    @_discrete
    def set_csv(self, text, *, separator=","):
        """Replace the displayed dataset through Atlas's native CSV parser."""
        with _EDITS.hold(self, message="table data replacement cannot reenter the same table"):
            before = self._stamp()
            names, body = _csv_grid(text, separator)
            if self._stamp() != before:
                raise RuntimeError("table changed during CSV ingestion")
            candidate = self._prepare(names, body)
            if candidate is not None:
                self._publish(candidate)
        return self

    def restore(self):
        """Restore the saved table's dataset, layout, styles and native family.

        Structural edits can change row, rule and glyph counts. The root keeps
        its scene and parents; selectors after restore address snapshot copies.
        """
        with _EDITS.hold(self, message="table restore cannot reenter its table"):
            if any(vars(member).get('_is_animating', False) for member in self.get_family()):
                raise RuntimeError("finish the active table animation before restoring")
            self._restore_snapshot(getattr(self, 'saved_state', None))
        return self

    def _restore_snapshot(self, saved):
        if not isinstance(saved, TableMobject):
            raise RuntimeError("table restore requires a saved table state")
        saved._structure()
        before = self._stamp()
        # The saved family may belong to another scene. Detaching through
        # the ordinary family copier also remaps each cell's content/anchor,
        # shared descendants, annotations, and their named references.
        source = m._copy_mobject_graph(saved, False, detach_bound=True)
        replacement = source.copy()
        original = self.copy()
        original_children = tuple(self.submobjects)
        if self._stamp() != before:
            raise RuntimeError("table changed during saved-state preparation")
        try:
            self.set_submobjects(tuple(replacement.submobjects))
            self.become(source)
        except BaseException as error:
            try:
                self.set_submobjects(original_children)
                m.Mobject.become(self, original)
            except BaseException as cleanup:
                BaseException.add_note(error, "table restore rollback failed: " + type(cleanup).__name__)
            raise
        self._table_headers, self._table_values = source.headers, source.values
        self._table_layout_size = source._table_layout_size
        self._table_colors, self._table_font_size = source._table_colors, source._table_font_size
        for name in ('_restore_cells', '_restore_rules'):
            if name in vars(replacement):
                setattr(self, name, vars(replacement)[name])
            else:
                vars(self).pop(name, None)
        if vars(source).get('_table_data_partial', False):
            self._table_data_partial = True
        else:
            vars(self).pop('_table_data_partial', None)
        return self

    def _animate_restore(self):
        return m.Restore(self)

    restore._override_animate = _animate_restore

    def _row_sort(self, column, key, reverse):
        if vars(self).get('_table_data_partial', False) or any(
                vars(obj).get('_is_animating', False) or getattr(obj, 'locked_data_keys', ())
                for obj in self.get_family()):
            raise RuntimeError("finish the active table animation or release its locks before sorting")
        before = self._stamp()
        column = self._column(column)
        rows = len(self.values)
        values = self.values
        order = sorted(range(rows), key=lambda i: values[i][column] if key is None
                       else key(values[i][column]), reverse=reverse)
        if self._stamp() != before:
            raise RuntimeError("table changed while evaluating its sort keys")
        if order == list(range(rows)):
            return None

        return order

    def _position_sorted_rows(self, order):
        rows, cols = self.shape
        # Native horizontal rules supply the actual row bands, including
        # multiline heights and the current table's affine orientation.
        rules = self._table_rules
        tops = [rule.get_start().copy() for rule in rules.submobjects[1:rows + 1]]
        tops.append(self._table_anchors[0].get_center())
        cursor = tops[0].copy()
        # Fixed table parts also participate in alias admission. An annotation
        # may share a child with a header, rule, or the root's own annotation.
        owned = (self._table_rules, self._table_cells, self._table_anchors)
        fixed = [*self._table_cells.submobjects[:cols], rules[0], rules[1],
                 *rules.submobjects[rows + 1:], self._table_anchors,
                 *(member for member in self.submobjects if member not in owned)]
        groups = [(fixed, np.zeros(3))]
        for dest, src in enumerate(order):
            cells = self._table_cells.submobjects[(src + 1) * cols:(src + 2) * cols]
            groups.append((cells, cursor - tops[src]))
            if dest:
                groups.append(((rules[1 + dest],), cursor - tops[dest]))
            cursor = cursor + (tops[src + 1] - tops[src])

        # A drawable shared across independently moving rows has no single
        # destination. For equal movements, translate its family only once.
        moves, owners = {}, {}
        for members, delta in groups:
            shift = tuple(delta)
            if not np.isfinite(delta).all():
                raise ValueError("table row placement must be finite")
            for member in members:
                for child in member.get_family():
                    if owners.setdefault(id(child), shift) != shift:
                        raise ValueError("shared table members require conflicting row movements")
            moves.setdefault(shift, []).extend(members)
        for shift, members in moves.items():
            if any(shift):
                band = m.Group(*members)
                try:
                    band.shift(shift)
                finally:
                    band.remove(*members)

    def _install_sort_pose(self, source):
        # Row translations never change record topology. Copy world-space
        # rows into their existing storage so exported glyph views stay live.
        for live, saved in zip(self.get_family(), source.get_family(), strict=True):
            if live.get_num_points():
                live.get_points()
                saved.get_points()
                live.data[:] = saved.data
            elif not live.submobjects:
                live.shift(saved.get_center() - live.get_center())

    def _commit_row_order(self, order):
        if order is None:
            return
        cols = len(self.headers)
        cells = tuple(self._table_cells.submobjects)
        values = tuple(self.values[i] for i in order)
        self._table_cells.set_submobjects([
            *cells[:cols], *(cell for i in order for cell in cells[(i + 1) * cols:(i + 2) * cols])
        ])
        self._table_values = values

    def sort_rows(self, column, *, key=None, reverse=False):
        """Stably sort rows by column name or index; key receives displayed cell text."""
        with _EDITS.hold(self, message="table sorting cannot reenter its table"):
            order = self._row_sort(column, key, reverse)
            if order is not None:
                initial = self.copy()
                original_cells = tuple(self._table_cells.submobjects)
                try:
                    self._position_sorted_rows(order)
                    self._commit_row_order(order)
                except BaseException as error:
                    try:
                        self._table_cells.set_submobjects(original_cells)
                        self._install_sort_pose(initial)
                    except BaseException as cleanup:
                        BaseException.add_note(error, "table sort rollback failed: " + type(cleanup).__name__)
                    raise
        return self

    def animate_sort_rows(self, column, *, key=None, reverse=False, **kwargs):
        """Move the original row families to their sorted positions at playback."""
        return TableRowSort(self, column, key=key, reverse=reverse, **kwargs)

    sort_rows._override_animate = animate_sort_rows

    def animate_data(self, rows, *, headers=None, **animation_config):
        """Morph an equal-shaped table using the normal Transform lifecycle.

        The target is laid out at begin (so Succession observes earlier edits).
        Values expose the last committed grid during a morph. Full endpoints
        commit exact glyph families; a partial final endpoint remains visual
        and cannot be reflowed until completed or a checkpoint is restored.
        Shape changes are discrete set_data operations.
        """
        names, body = _grid(self.headers if headers is None else headers, rows)
        if (len(body), len(names)) != self.shape:
            raise ValueError("table morphs require the same shape; use set_data for row/column changes")
        return TableDataAnimation(self, names, body, **animation_config)


class TableDataAnimation(m.Transform):
    """Native geometry morph with committed table-data endpoint semantics."""
    def __init__(self, table, headers, rows, **kwargs):
        if not isinstance(table, TableMobject):
            raise TypeError("table data animation requires a TableMobject")
        self._data_headers, self._data_rows = _grid(headers, rows)
        self._sampled_alphas = []
        self._table_initial = None
        super().__init__(table, None, **kwargs)

    def begin(self):
        self.mobject._structure()
        if (len(self._data_rows), len(self._data_headers)) != self.mobject.shape:
            raise ValueError("table shape changed before the data animation began")
        # Only semantic endpoint data is retained on the animation, never an
        # active-invocation lock on the copied mobject.
        self._table_initial = self.mobject.copy()
        self._cell_owner = self.mobject._table_cells
        target = self.mobject.copy()
        target.set_data(self._data_rows, headers=self._data_headers)
        self.target_mobject = target
        return super().begin()

    def interpolate_mobject(self, alpha):
        if self._cell_owner is not self.mobject._table_cells:
            raise RuntimeError("table was restored after the data animation began")
        self._sampled_alphas = []
        return super().interpolate_mobject(alpha)

    def interpolate_submobject(self, submobject, start, target, alpha):
        self._sampled_alphas.append(float(alpha))
        return super().interpolate_submobject(submobject, start, target, alpha)

    def finish(self):
        if self._table_initial is None:
            return
        if self._cell_owner is not self.mobject._table_cells:
            raise RuntimeError("table was restored after the data animation began")
        super().finish()
        if self._sampled_alphas and all(value >= 1 for value in self._sampled_alphas):
            self.mobject._publish(self.target_mobject)
        elif self._sampled_alphas and all(value <= 0 for value in self._sampled_alphas):
            self.mobject._publish(self._table_initial)
        else:
            self.mobject._table_data_partial = True
            return
        self._table_initial = None

    def abort(self):
        initial, self._table_initial = self._table_initial, None
        if initial is None or self._cell_owner is not self.mobject._table_cells:
            return
        try:
            super().abort()
        finally:
            self.mobject._publish(initial)


class TableRowSort(m.Transform):
    """Transform live row geometry and publish the permutation at a full endpoint."""

    def __init__(self, table, column, *, key=None, reverse=False, **kwargs):
        self._sort_args = column, key, reverse
        self._sort_initial = None
        super().__init__(table, None, **kwargs)

    def begin(self):
        if self._sort_initial is not None:
            self.abort()
        table = self.mobject
        with _EDITS.hold(table, message="table sorting cannot reenter its table"):
            self._sort_order = table._row_sort(*self._sort_args)
            before = table._stamp()
            target = table.copy()
            if self._sort_order is not None:
                target._position_sorted_rows(self._sort_order)
            if table._stamp() != before:
                raise RuntimeError("table changed while preparing its row animation")
            self._cell_owner = table._table_cells
            self._sort_cells = tuple(table._table_cells.submobjects)
            self._sort_values = table.values
            self._sort_initial = table.copy()
            try:
                self.target_mobject = target
                return super().begin()
            except BaseException as error:
                self._recover_sort(error)
                raise

    def interpolate_mobject(self, alpha):
        if self._cell_owner is not self.mobject._table_cells:
            raise RuntimeError("table was restored after the row sort began")
        self._sort_at_start = self._sort_at_end = True
        try:
            return super().interpolate_mobject(alpha)
        except BaseException as error:
            self._recover_sort(error)
            raise

    def interpolate_submobject(self, submobject, start, target, alpha):
        self._sort_at_start &= alpha <= 0
        self._sort_at_end &= alpha >= 1
        return super().interpolate_submobject(submobject, start, target, alpha)

    def finish(self):
        if self._sort_initial is None:
            return
        table = self.mobject
        if self._cell_owner is not table._table_cells:
            raise RuntimeError("table was restored after the row sort began")
        with _EDITS.hold(table, message="table sorting cannot reenter its table"):
            try:
                super().finish()
                if self._sort_at_end:
                    table._install_sort_pose(self.target_mobject)
                    table._commit_row_order(self._sort_order)
                elif self._sort_at_start:
                    table._install_sort_pose(self._sort_initial)
                else:
                    table._table_data_partial = True
                    return
                vars(table).pop('_table_data_partial', None)
                self._sort_initial = None
            except BaseException as error:
                self._recover_sort(error)
                raise

    def clean_up_from_scene(self, scene):
        if self.replace_mobject_with_target_in_scene:
            # The interpolation target kept the original row order so glyphs
            # traveled with their cells. A requested scene replacement needs
            # the committed row inventory as well as the displayed geometry.
            self.target_mobject = self.mobject.copy()
        return super().clean_up_from_scene(scene)

    def _recover_sort(self, error):
        try:
            self.abort()
        except BaseException as cleanup:
            BaseException.add_note(error, "table sort cleanup failed: " + type(cleanup).__name__)

    def abort(self):
        initial, self._sort_initial = self._sort_initial, None
        if initial is None or self._cell_owner is not self.mobject._table_cells:
            return
        try:
            super().abort()
        finally:
            table = self.mobject
            table._table_cells.set_submobjects(self._sort_cells)
            table._install_sort_pose(initial)
            table._table_values = self._sort_values
            vars(table).pop('_table_data_partial', None)


class _TableRestore(m.Restore):
    """Interpolate ordinary Transform geometry and publish exact table endpoints."""

    def __init__(self, mobject, *args, **kwargs):
        super().__init__(mobject, *args, **kwargs)
        self._saved = self.target_mobject
        self._initial = None

    def begin(self):
        if self._initial is not None:
            self.abort()
        table = self.mobject
        with _EDITS.hold(table, message="table restore cannot reenter its table"):
            if (vars(table).get('_table_data_partial', False)
                    or any(vars(obj).get('_is_animating', False) for obj in table.get_family())):
                raise RuntimeError("finish the active table morph or restore a checkpoint before animating")
            if not isinstance(self._saved, TableMobject):
                raise TypeError("animated table restore requires a saved TableMobject")
            table._structure()
            self._saved._structure()
            # Keep a pristine destination. Transform may pad glyphs in its
            # working target to align different strings for interpolation.
            self._destination = m._copy_mobject_graph(self._saved, False, detach_bound=True)
            self.target_mobject = self._destination.copy()
            self._cell_owner = table._table_cells
            self._initial = table.copy()
            self._original_children = [(member, tuple(member.submobjects))
                                       for member in table.get_family()]
            # Transform can pad cell/rule families when the saved grid has a
            # different shape. Selectors still address the source's real
            # members until a complete endpoint commits. FamilyRefs remaps
            # these selections for copies of a partway-through animation.
            table._restore_cells = FamilyRefs(table._table_cells.submobjects)
            table._restore_rules = FamilyRefs(table._table_rules.submobjects)
            try:
                return super().begin()
            except BaseException as error:
                self._recover(error)
                raise

    def interpolate_mobject(self, alpha):
        if self._cell_owner is not self.mobject._table_cells:
            raise RuntimeError("table was restored after the animation began")
        self._at_start = self._at_end = True
        try:
            return super().interpolate_mobject(alpha)
        except BaseException as error:
            self._recover(error)
            raise

    def interpolate_submobject(self, submobject, start, target, alpha):
        self._at_start &= alpha <= 0
        self._at_end &= alpha >= 1
        return super().interpolate_submobject(submobject, start, target, alpha)

    def finish(self):
        if self._initial is None:
            return
        table = self.mobject
        if self._cell_owner is not table._table_cells:
            raise RuntimeError("table was restored after the animation began")
        with _EDITS.hold(table, message="table restore cannot reenter its table"):
            try:
                super().finish()
                if self._at_end:
                    table._restore_snapshot(self._destination)
                elif self._at_start:
                    self._restore_initial()
                else:
                    table._table_data_partial = True
                    return
                self._initial = self._original_children = None
            except BaseException as error:
                self._recover(error)
                raise

    def clean_up_from_scene(self, scene):
        if self.replace_mobject_with_target_in_scene:
            self.target_mobject = self.mobject.copy()
        return super().clean_up_from_scene(scene)

    def _recover(self, error):
        try:
            self.abort()
        except BaseException as cleanup:
            BaseException.add_note(error, "table animation rollback failed: " + type(cleanup).__name__)

    def abort(self):
        if self._initial is None or self._cell_owner is not self.mobject._table_cells:
            return
        try:
            super().abort()
        finally:
            self._restore_initial()
            self._initial = self._original_children = None

    def _restore_initial(self):
        # Undo alignment padding using the original edges so existing cell,
        # glyph, rule and annotation handles still refer to the live table.
        for member, children in self._original_children:
            if tuple(member.submobjects) != children:
                member.set_submobjects(children)
        self.mobject.become(self._initial)
        for name in ('_restore_cells', '_restore_rules', '_table_data_partial'):
            vars(self.mobject).pop(name, None)


TableMobject._fmn_restore_animation = _TableRestore
