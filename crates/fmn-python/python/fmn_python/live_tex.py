"""Live numeric spans over Scribe's byte map and Marionette's native families.

Only source/path bookkeeping lives here. DecimalNumber owns native number
layout, and the existing mobject operations own placement, style, adoption,
copying and animation. No expression is re-typeset or re-rendered to find it.
"""
from __future__ import annotations

from bisect import bisect_left, bisect_right
import math
import operator
from typing import Any

_TOKEN = r"\decimalmob"


def _rewrite(source, edits):
    chunks, cursor = [], 0
    for start, end in edits:
        if start < cursor or end <= start:
            raise ValueError("numeric TeX selections overlap or are empty")
        chunks.extend((source[cursor:start], _TOKEN))
        cursor = end
    chunks.append(source[cursor:])
    return "".join(chunks)


def _rewrite_parts(tex, source, edits, rewritten):
    parts = list(tex.tex_strings)
    separator = getattr(tex, "_tex_arg_separator", " ")
    if separator.join(parts) != source:
        raise ValueError("Tex argument metadata disagrees with its source")
    result, offset = [], 0
    for part in parts:
        end = offset + len(part)
        chunks, cursor = [], offset
        for start, stop in edits:
            if stop <= offset or start >= end:
                continue
            left, right = max(offset, start), min(end, stop)
            chunks.append(source[cursor:left])
            if offset <= start < end:
                chunks.append(_TOKEN)
            cursor = right
        chunks.append(source[cursor:end])
        result.append("".join(chunks))
        offset = end + len(separator)
    if separator.join(result) != rewritten:
        raise ValueError("numeric replacement cannot remove a TeX argument separator")
    return result


def _source_map(source, edits):
    boundaries, count = [0], 0
    for char in source:
        count += len(char.encode("utf-8"))
        boundaries.append(count)
    rows, shift = [], 0
    for start, end in edits:
        low, high = boundaries[start], boundaries[end]
        new_low = low + shift
        shift += len(_TOKEN) - (high - low)
        rows.append((low, high, new_low, high + shift, shift))
    starts = [row[0] for row in rows]

    def boundary(value, *, right=False):
        index = bisect_right(starts, value) - 1
        if index < 0:
            return value
        low, high, new_low, new_high, shift = rows[index]
        if value == low:
            return new_low
        if value < high:
            return new_high if right else new_low
        return value + shift

    return set(boundaries), rows, boundary


def _resolve(tex, paths):
    """Freeze native parents before edits; keep unmapped decorations intact."""
    if len(set(paths)) != len(paths):
        raise ValueError("Tex span map contains duplicate family paths")
    ordered = sorted(paths)
    for left, right in zip(ordered, ordered[1:]):
        if right[:len(left)] == left:
            raise ValueError("Tex span map contains overlapping family paths")
    nodes, children = {(): tex}, {}
    for path in paths:
        prefix = ()
        for index in path:
            if isinstance(index, bool) or not isinstance(index, int) or index < 0:
                raise ValueError("Tex span map contains an invalid family index")
            if prefix not in children:
                children[prefix] = tuple(nodes[prefix].submobjects)
            if index >= len(children[prefix]):
                raise ValueError("Tex span map no longer matches its native family")
            following = (*prefix, index)
            nodes[following] = children[prefix][index]
            prefix = following
    return nodes, children


def _validate_source_ownership(spans, ranges, selections):
    """Admit complete ink while retaining macro-generated enclosing decoration.

    Ranges are ordered, disjoint UTF-8 byte intervals, as checked by _rewrite.
    Native spans may enclose several selected arguments; such ink keeps its
    handle. A span crossing only one boundary cannot be partly overwritten.
    """
    starts = [start for start, _ in ranges]
    ends = [end for _, end in ranges]
    owned = [[] for _ in ranges]
    for ordinal, (low, high) in enumerate(spans):
        first = bisect_right(ends, low)
        after = bisect_left(starts, high)
        if first >= after:
            continue
        start, end = ranges[first]
        if first + 1 == after and start <= low and high <= end:
            owned[first].append(ordinal)
        elif low <= start and ranges[after - 1][1] <= high:
            # The macro's rule/decoration can own its entire call site even
            # when a selected argument occupies only a portion of that site.
            continue
        else:
            raise ValueError(
                "numeric TeX selection crosses an indivisible native source span"
            )
    if any(not ordinals for ordinals in owned):
        raise ValueError("numeric TeX selection contains no complete native ink")
    if any(tuple(ordinals) != selected for ordinals, selected in zip(owned, selections)):
        raise ValueError("numeric TeX selection disagrees with native source ownership")


def _note(error, cleanup):
    try:
        error.add_note("live TeX rollback also failed: " + type(cleanup).__name__)
    except BaseException:
        pass


def install_live_tex(native: Any) -> None:
    """Bind the existing Tex class, preserving all qualified class identities."""
    g = vars(native)
    if g.get("_FMN_LIVE_TEX_INSTALLED", False):
        return
    Tex, Decimal, VGroup, VMobject = (g[name] for name in ("Tex", "DecimalNumber", "VGroup", "VMobject"))

    def replace_values(self, substring, value, index, replace_all, config, *, explicit):
        if explicit:
            if not isinstance(substring, str):
                raise TypeError("live TeX selector must be a string")
            if not substring:
                raise ValueError("live TeX selector must not be empty")
        index = operator.index(index)
        occurrences = [
            (span, tuple(ordinals))
            for span, ordinals in zip(self.find_spans_by_selector(substring),
                                      self._selected_string_ordinals(substring))
            if explicit or ordinals
        ]
        if explicit and replace_all:
            if not occurrences:
                return VGroup()
        elif not occurrences or index >= len(occurrences):
            if explicit:
                raise IndexError("live TeX selector occurrence is out of range")
            return VMobject()
        selected = occurrences if replace_all else [occurrences[index]]
        selected = sorted(selected, key=lambda entry: entry[0])
        source = self.string
        spans = tuple(tuple(span) for span in self._string_sub_spans)
        paths = tuple(tuple(path) for path in self._string_sub_paths)
        if len(spans) != len(paths):
            raise ValueError("Tex source spans and family paths have different lengths")
        nodes, children = _resolve(self, paths)
        edits = [span for span, _ in selected]
        rewritten = _rewrite(source, edits)
        parts = _rewrite_parts(self, source, edits, rewritten)
        boundaries, mapped, boundary = _source_map(source, edits)
        if any(len(span) != 2 or span[0] not in boundaries or span[1] not in boundaries
               or span[0] > span[1] for span in spans):
            raise ValueError("Tex source spans must be valid UTF-8 byte intervals")
        _validate_source_ownership(
            spans, [(row[0], row[1]) for row in mapped],
            [ordinals for _, ordinals in selected],
        )
        for _, ordinals in selected:
            selected_spans = [spans[ordinal] for ordinal in ordinals]
            if len(set(selected_spans)) != len(selected_spans):
                # A macro may materialize one argument in several positions.
                # One DecimalNumber cannot replace those independent copies:
                # merging their bounding boxes silently deletes mathematics.
                raise ValueError(
                    "numeric TeX source expands into multiple native occurrences; "
                    "use separately authored numeric spans for independent live readouts"
                )
        claimed = [ordinal for _, ordinals in selected for ordinal in ordinals]
        if len(set(claimed)) != len(claimed):
            raise ValueError("numeric TeX selections share a native source primitive")
        if paths == ((),) and edits != [(0, len(source))]:
            raise ValueError("a whole-entry Tex span requires a whole-source numeric replacement")

        if not explicit and "num_decimal_places" not in config:
            config["num_decimal_places"] = len(substring.split(".", 1)[1]) if "." in substring else 0
        # Build every replacement and its detached placement/style before
        # changing a live parent. A later formatting error cannot splice half
        # of a replace_all request into the scene.
        replacements, by_first, removed, actions = [], {}, set(), {}
        for row, (_, ordinals) in zip(mapped, selected):
            first = ordinals[0]
            decimal = Decimal(value if explicit else float(value), **config)
            if explicit:
                # DecimalNumber owns normalization (including exact integers
                # and NumPy complex scalars). Standalone real readouts permit
                # inf/nan display tokens; a new live formula binding, like its
                # native counterpart, must start with a finite numeric value.
                initial = decimal.get_value()
                if (not isinstance(initial, int)
                        and not (math.isfinite(initial.real) and math.isfinite(initial.imag))):
                    raise ValueError("live TeX values must have finite real and imaginary components")
            part = VGroup(*(nodes[paths[ordinal]].copy() for ordinal in ordinals))
            decimal.replace(part)
            # A temporary VGroup's default color is not the selected glyph's
            # color. Read style from the actual first source primitive.
            decimal.match_style(nodes[paths[first]])
            replacements.append(decimal)
            by_first[first] = (decimal, (row[2], row[3]))
            removed.update(ordinals[1:])
            for ordinal in ordinals:
                actions[paths[ordinal]] = decimal if ordinal == first else None

        root_replacement = () in actions
        plans, remaps = {}, {}
        if root_replacement:
            plans[()] = (self, tuple(self.submobjects), (replacements[0],))
        else:
            for path in actions:
                parent = path[:-1]
                if parent in plans:
                    continue
                old, new, indices = children[parent], [], {}
                for old_index, child in enumerate(old):
                    child_path = (*parent, old_index)
                    replacement = actions.get(child_path, child)
                    if replacement is not None:
                        indices[old_index] = len(new)
                        new.append(replacement)
                plans[parent] = (nodes[parent], old, tuple(new))
                remaps[parent] = indices
            # One shared parent cannot accept two different splices through
            # separate aliases. Refuse before changing either path.
            edited_ids = {id(parent) for parent, _, _ in plans.values()}
            seen_ids = set()
            for node in nodes.values():
                marker = id(node)
                if marker in edited_ids and marker in seen_ids:
                    raise ValueError("numeric TeX edits alias a shared parent through multiple paths")
                seen_ids.add(marker)

        new_spans, new_paths = [], []
        for ordinal, (span, path) in enumerate(zip(spans, paths)):
            if ordinal in removed:
                continue
            replacement = by_first.get(ordinal)
            new_spans.append(replacement[1] if replacement else
                             (boundary(span[0]), boundary(span[1], right=True)))
            if root_replacement:
                new_paths.append([0])
            else:
                new_paths.append([remaps.get(path[:i], {}).get(index, index)
                                  for i, index in enumerate(path)])
        result = VGroup(*replacements) if replace_all else replacements[0]
        old_metadata = {name: self.__dict__[name] for name in (
            "string", "tex_string", "tex_strings", "_string_sub_spans", "_string_sub_paths",
        )}
        next_metadata = dict(string=rewritten, tex_string=rewritten, tex_strings=parts,
                             _string_sub_spans=new_spans, _string_sub_paths=new_paths)
        # The next typeset pass replaces the roots it owns and preserves any
        # authored decorations. A number spliced at the top level takes the
        # place of generated glyphs, including in copies of this formula.
        owned = vars(self).get("_fmn_string_children")
        if owned is not None and () in plans:
            generated = {id(part) for part in (*owned, *replacements)}
            next_metadata["_fmn_string_children"] = type(owned)(
                part for part in plans[()][2] if id(part) in generated)
            old_metadata["_fmn_string_children"] = owned
        root_points = self.get_points().copy() if root_replacement else None
        attempted = []
        try:
            if root_replacement:
                self.set_points(root_points[:0])
            for path in sorted(plans, key=lambda item: (-len(item), item)):
                parent, old, new = plans[path]
                attempted.append((parent, old))
                parent.set_submobjects(list(new))
            self.__dict__.update(next_metadata)
        except BaseException as error:
            # Include the failing parent: its authored override may raise
            # after completing the native splice. Never hide the first error.
            for parent, old in reversed(attempted):
                try:
                    parent.set_submobjects(list(old))
                except BaseException as cleanup:
                    _note(error, cleanup)
            if root_points is not None:
                try:
                    self.set_points(root_points)
                except BaseException as cleanup:
                    _note(error, cleanup)
            self.__dict__.update(old_metadata)
            raise
        return result

    def make_number_changeable(self, value, index=0, replace_all=False, **config):
        return replace_values(self, str(value), value, index, replace_all, config, explicit=False)

    def make_value_changeable(self, selector, value, index=0, replace_all=False, **config):
        """Replace selected source ink with an explicitly valued live readout.

        ``selector`` is literal source text, independent of the initial real or
        complex ``value``. DecimalNumber owns formatting and its default
        precision; the selected ink supplies paint, width, and center. The returned
        DecimalNumber is the installed child, ready for value animations.

        Negative indices select from the end. A missing single occurrence
        raises IndexError. ``replace_all=True`` returns independent readouts in
        a VGroup (empty when no occurrence matches). A matched occurrence with
        no complete native ink or one crossing an indivisible source primitive
        raises ValueError. Every replacement is prepared before the first live
        splice, so a refused edit is atomic.
        """
        return replace_values(self, selector, value, index, replace_all, config, explicit=True)

    def make_values_changeable(self, selector, value, **config):
        """Replace all literal occurrences with independent live readouts.

        This is the all-occurrence form of make_value_changeable. It returns
        a VGroup in source order, including an empty group for no match.
        """
        return replace_values(self, selector, value, 0, True, config, explicit=True)

    for method in (make_number_changeable, make_value_changeable, make_values_changeable):
        method.__qualname__ = Tex.__qualname__ + "." + method.__name__
        method.__module__ = Tex.__module__
        setattr(Tex, method.__name__, method)
    g["_FMN_LIVE_TEX_INSTALLED"] = True
