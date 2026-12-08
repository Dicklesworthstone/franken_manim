"""Native typesetting inside the ordinary VMobject initialization lifecycle.

Scribe owns glyph outlines and byte spans. This adapter publishes its detached
candidate without replacing the subclass's record schema or hook-owned children.
No SVG parser, second typesetter, or substitute interpolation is introduced.
"""
from __future__ import annotations

import abc
import inspect
from .coordinate_lifecycle import _bind
from .copying import FamilyRefs
from .invocation import InvocationGuard


_initializing = InvocationGuard()
_text_regenerating = InvocationGuard()


# The Reference's StringMobject (an ABC) declares these render-twice steps
# abstract; Tex and MarkupText implement them.
_ABSTRACT_STRING_STEPS = (
    "get_attr_dict_from_command_pair", "get_command_flag", "get_command_matches",
    "get_command_string", "get_configured_items", "get_content_prefix_and_suffix",
    "get_svg_string_by_content", "replace_for_content", "replace_for_matching",
)


def explicit_channel_colors(style):
    """Resolve genuine caller colors before native defaults enter the recipe.

    A channel keyword wins over the color shorthand, which still supplies the
    other channel. Do not use this on dictionaries already filled with concrete
    constructor defaults: those defaults must not mask a caller's color.
    """
    result = dict(style)
    color = result.get("color")
    if color is not None and any(result.get(key) is not None
                                 for key in ("fill_color", "stroke_color")):
        result.pop("color")
        for key in ("fill_color", "stroke_color"):
            if result.get(key) is None:
                result[key] = color
    return result


def typesetting_value(g, obj, section, key):
    """Resolve an object's empty public sentinel against its captured default."""
    value = getattr(obj, key)
    if isinstance(value, str) and not value:
        captured = vars(obj).get("_fmn_default_" + key)
        return captured if captured is not None else g["_typesetting_default"](section, key, value)
    return value


def initialize_string(g, obj, style):
    """Recipe fields must already exist before init_data/init_points execute."""
    with _initializing.hold(obj, message="StringMobject initialization is already active"):
        g["_preflight_vmobject_style_kwargs"](style)
        obj._fmn_string_style = dict(style)
        obj._string_sub_spans, obj._string_sub_paths = [], []
        obj._fmn_string_children = FamilyRefs()
        options = dict(style)
        options.setdefault("fill_opacity", 1.0)
        options.setdefault("stroke_width", 0.0)
        options.setdefault("fill_color", obj.base_color)
        # VMobject dispatches init_colors after native data/points/uniforms.
        # Apply the TeX color map only after that public hook has completed.
        g["_init_native_vmobject"](obj, options)


def sort_string_children(obj, sort, *args, **kwargs):
    """Keep source ordinals attached to their glyphs through a public sort."""
    paths = vars(obj).get("_string_sub_paths")
    if not paths:
        return sort(*args, **kwargs)
    previous = tuple(obj.submobjects)
    original_paths = tuple(map(tuple, paths))
    try:
        return sort(*args, **kwargs)
    finally:
        # An authored override may call the real sort and then raise.
        # Inspect the published list in either case before passing control back.
        _remap_sorted_paths(obj, paths, original_paths, previous)


def _remap_sorted_paths(obj, paths, original_paths, previous):
    current = tuple(obj.submobjects)
    if (vars(obj).get("_string_sub_paths") is not paths or tuple(map(tuple, paths)) != original_paths
            or len(current) != len(previous) or all(a is b for a, b in zip(previous, current))):
        return

    # Follow the actual permutation, including a subclass's sort override.
    # Match repeated references in stable occurrence order. A hook replacing
    # children or their metadata owns the resulting mapping.
    positions = {}
    for index in range(len(current) - 1, -1, -1):
        positions.setdefault(id(current[index]), []).append(index)
    remap = {}
    for index, child in enumerate(previous):
        matches = positions.get(id(child))
        if not matches:
            return
        remap[index] = matches.pop()
    obj._string_sub_paths = [
        [remap.get(path[0], path[0]), *path[1:]] if path else [] for path in paths
    ]


def _reclass_leaves(g, candidate, paths, path_string_config):
    """Give each typeset leaf the Reference's class (fm-15k9).

    The Reference builds strings through SVGMobject: every glyph is a
    VMobjectFromSVGPath, and every TeX rule (fraction bar, radical
    overline) is the Rectangle of dvisvgm's <rect>. Native storage is
    unchanged; only the leaf's Python class moves. A rule's contour runs
    from its bottom-right corner, so its start anchors are the Reference's
    vertices. Strings without kinds (Text, MarkupText) are all glyphs.
    A glyph's VMobject fields are the constructor's, given the string's
    path_string_config as the Reference's VMobjectFromSVGPath is (Text
    passes use_simple_quadratic_approx=True).
    """
    kinds = getattr(candidate, "_string_sub_kinds", None) or ["glyph"] * len(paths)
    if len(kinds) != len(paths):
        raise ValueError("native string kinds do not match its span paths")
    glyph_class, rule_class = g["VMobjectFromSVGPath"], g["Rectangle"]
    seed = g["_seed_vmobject_fields"]
    fields = inspect.signature(seed).parameters
    glyph_fields = {
        key: value for key, value in path_string_config.items() if key in fields and key != "mob"
    }
    for path, kind in zip(paths, kinds):
        leaf = candidate
        for index in path:
            leaf = leaf.submobjects[index]
        if kind == "rule":
            leaf.__class__ = rule_class
            leaf.vertices = leaf.get_start_anchors()
            leaf.width, leaf.height = leaf.get_width(), leaf.get_height()
        else:
            leaf.__class__ = glyph_class
            leaf.transform_cache = None
            leaf.path_obj = None
            if glyph_fields:
                seed(leaf, **glyph_fields)


def _publish(g, obj, candidate, specs):
    g["_hang_native_children"](candidate, specs)
    spans = list(candidate._string_sub_spans)
    paths = [list(path) for path in candidate._string_sub_paths]
    previous = {id(child) for child in getattr(obj, "_fmn_string_children", ())}
    retained = [child for child in obj.submobjects if id(child) not in previous]
    children = tuple(candidate.submobjects)
    offset = len(retained)
    if any(not path or not 0 <= path[0] < len(children) for path in paths):
        raise ValueError("native string span paths do not identify glyph children")
    _reclass_leaves(g, candidate, paths, getattr(obj, "path_string_config", None) or {})
    # Rebase only the first component: TeX parts retain their nested structure.
    paths = [[path[0] + offset, *path[1:]] for path in paths]
    # Plain tuples keep shallow references under the public copy contract.
    # FamilyRefs are remapped by the shared copier, so a copied string claims
    # its own glyphs, not the original's objects (and stay collectable).
    owned = FamilyRefs(children)
    obj.set_points(candidate.get_points())
    obj.set_submobjects([*retained, *children])
    obj._string_sub_spans, obj._string_sub_paths = spans, paths
    obj._fmn_string_children = owned
    return obj


def install_string_lifecycle(native):
    g = vars(native)
    if g.get("_FMN_STRING_LIFECYCLE_INSTALLED", False):
        return
    Markup, Tex = g["MarkupText"], g["Tex"]

    def init_colors(self):
        # The Reference's StringMobject passes no fill opacity and a zero
        # stroke width to its own VMobject init, so its point-less root
        # reports 0 for both while the glyphs carry the paint (fm-78b6).
        self.set_fill(opacity=0.0, recurse=False)
        self.set_stroke(width=0.0, recurse=False)
        # Only explicit caller styles override the native per-glyph paints.
        # Give the mutating style adapter a fresh dictionary on every call.
        g["_apply_vmobject_style_kwargs"](self, dict(self._fmn_string_style))
        return self

    def text_points(self):
        from .text_authoring import text_recipe, apply_text_colors
        with _text_regenerating.hold(self, message="Text regeneration is already active"):
            source = str(self.text)
            is_code = isinstance(self, g["Code"])
            if is_code and source == self.string and not _initializing.busy(self):
                # Code and text are public source aliases. An edited code
                # field is authoritative while text still names the last build.
                source = str(getattr(self, "code", source))
            options, maps, gradient = text_recipe(g, self, source)
            candidate = g["_native_shell_factory"]()
            specs = g["_build_styled_text"](
                candidate, g["_native_shell_factory"], source,
                type(self)._native_markup, type(self)._hoist_descendant_records, options,
            )
            _publish(g, self, candidate, specs)
            self.text = self.string = source
            self.font_size = options["font_size"]
            self.lsh = options["line_spacing"]
            self.gradient = gradient
            for name, value in maps.items():
                setattr(self, name, value)
            # The last built recipe is diagnostic/checkpoint data, never the
            # authority for a subsequent rebuild of writable public fields.
            self._fmn_text_options = options
            if is_code:
                self.code, self.native_font = source, options["font"]
            if not _initializing.busy(self):
                self.init_colors()
                apply_text_colors(self)
            return self

    def tex_points(self):
        with _text_regenerating.hold(self, message="Tex regeneration is already active"):
            separator = getattr(self, "_tex_arg_separator", " ")
            source = separator.join(self.tex_strings).strip()
            previous_source = self.string
            # Selectors and OldTex isolation hooks read self.string. Resolve
            # them against the edited recipe; keep the old published source
            # and family intact if parsing or isolate validation fails.
            self.string = source
            try:
                if self._native_group_single_part:
                    parts, separator = self._isolate_segments(separator)
                else:
                    parts, separator = [source], ""
                source = separator.join(parts)
                candidate = g["_native_shell_factory"]()
                specs = candidate._build_tex(
                    g["_native_shell_factory"], parts, separator,
                    bool(self._native_text_mode), self.font_size, None,
                    bool(self._native_group_single_part),
                    typesetting_value(g, self, "tex", "template"), self.additional_preamble,
                    g["_tex_line_align"](self.alignment, bool(self._native_text_mode)),
                )
                if not _initializing.busy(self) and not self._native_group_single_part:
                    self.string = source
                    self._check_isolate_spans(candidate._string_sub_spans)
            finally:
                self.string = previous_source
            _publish(g, self, candidate, specs)
            self.string = self.tex_string = source
            if not _initializing.busy(self):
                # Match construction and Text regeneration: establish the
                # authored base style before source-specific color overrides.
                if self._native_group_single_part and hasattr(self, "break_up_by_substrings"):
                    self.break_up_by_substrings(parts)
                self.init_colors()
                self.set_color_by_tex_to_color_map(self.tex_to_color_map)
            return self

    def tex_path_count(self, substr):
        if not isinstance(substr, str):
            raise TypeError("substring must be a string")
        selections = self._selected_string_ordinals(substr)
        for ordinals in selections:
            if ordinals:
                return len(ordinals)
        if selections:
            return 0
        return g["_tex_substring_path_count"](
            substr, bool(self._native_text_mode), typesetting_value(g, self, "tex", "template"),
            self.additional_preamble,
        )

    def tex_init(self, *tex_strings: str, font_size: int=48, alignment: str="\\centering", template: str="",
                 additional_preamble: str="", tex_to_color_map: dict={}, t2c: dict={}, isolate: Selector=[],
                 use_labelled_svg: bool=True, **kwargs):
        should_center = kwargs.pop("should_center", True)
        self.base_color = kwargs.pop("base_color", "#FFFFFF")
        self.protect = kwargs.pop("protect", ())
        default_template = g["_typesetting_default"]("tex", "template", "")
        effective_template = default_template if isinstance(template, str) and not template else template
        g["_validate_tex_options"](effective_template, additional_preamble, bool(self._native_text_mode))
        g["_tex_line_align"](alignment, bool(self._native_text_mode))
        colors = dict(t2c or {})
        colors.update(tex_to_color_map or {})
        isolate = [] if isolate is None else isolate
        if len(tex_strings) > 1:
            if isinstance(isolate, (str, g["_re"].Pattern, tuple)):
                isolate = [isolate]
            isolate = [*(isolate or []), *tex_strings]
        self.alignment, self.template, self.additional_preamble = alignment, template, additional_preamble
        self._fmn_default_template = default_template
        self.tex_to_color_map = colors
        self.use_labelled_svg, self.isolate = bool(use_labelled_svg), isolate
        separator = getattr(self, "_tex_arg_separator", " ")
        self.tex_strings = [str(part) for part in tex_strings]
        if self.tex_strings:
            self.tex_strings[0] = self.tex_strings[0].lstrip()
            self.tex_strings[-1] = self.tex_strings[-1].rstrip()
        self.tex_string = separator.join(self.tex_strings).strip()
        if not self.tex_string:
            self.tex_strings, self.tex_string = [r"\\"], r"\\"
        self.string, self.font_size = self.tex_string, float(font_size)
        initialize_string(g, self, explicit_channel_colors(kwargs))
        self._validate_isolate_spans()
        self.set_color_by_tex_to_color_map(colors)
        if should_center:
            self.center()

    _bind(Markup, "init_points", text_points)
    _bind(Tex, "init_points", tex_points)
    tex_path_count.__annotations__ = dict(Tex.substr_to_path_count.__annotations__)
    _bind(Tex, "substr_to_path_count", tex_path_count)
    _bind(Tex, "__init__", tex_init)
    # Distinct functions keep correct defining-class introspection on aliases.
    def text_colors(self):
        return init_colors(self)
    def tex_colors(self):
        return init_colors(self)
    _bind(Markup, "init_colors", text_colors)
    _bind(Tex, "init_colors", tex_colors)
    # StringMobject() raises the Reference's TypeError, and a direct subclass
    # must implement these steps, as with the Reference's ABC. The portal's
    # by-name refusers stay their bodies. MarkupText, Tex and their portal
    # subclasses keep the empty abstract sets they were created with.
    base = g["StringMobject"]
    for name in _ABSTRACT_STRING_STEPS:
        member = vars(base)[name]
        getattr(member, "__func__", member).__isabstractmethod__ = True
    abc.update_abstractmethods(base)
    g["_FMN_STRING_LIFECYCLE_INSTALLED"] = True
