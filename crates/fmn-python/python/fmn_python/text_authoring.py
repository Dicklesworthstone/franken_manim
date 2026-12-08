"""Native rich typography without SVG round-trips or rewritten source spans."""
from __future__ import annotations

from collections.abc import Mapping
from functools import wraps
import inspect
import itertools
import math
import operator
import re

_MAX_BYTES = 262_144
_MAX_ITEMS = 4096
_MAX_STYLE_WORK = 16_777_216


def _number(value, name, *, positive=False):
    result = float(value)
    if not math.isfinite(result) or (positive and result <= 0) or abs(result) > 3.4028234663852886e38:
        raise ValueError(name + " must be finite, f32-representable" + (" and positive" if positive else ""))
    return result


def _style_flag(value, name, positive):
    if not isinstance(value, str):
        raise TypeError(name + " must be a style name")
    normalized = value.upper()
    if normalized not in ("NORMAL", positive):
        raise ValueError(name + " supports NORMAL or " + positive)
    return normalized == positive


def _map(long, short, name):
    selected = long or short
    if not isinstance(selected, Mapping):
        raise TypeError(name + " must be a mapping")
    if len(selected) > _MAX_ITEMS:
        raise ValueError(name + " exceeds the 4096-entry budget")
    items = list(itertools.islice(selected.items(), _MAX_ITEMS + 1))
    if len(items) > _MAX_ITEMS:
        raise ValueError(name + " exceeds the 4096-entry budget")
    return dict(items)


def _stops(g, values, name):
    if isinstance(values, (str, bytes)):
        raise TypeError(name + " must be an iterable of colors, not one color string")
    stops = tuple(itertools.islice(iter(values), _MAX_ITEMS + 1))
    if len(stops) > _MAX_ITEMS:
        raise ValueError(name + " exceeds the 4096-stop budget")
    # Freeze colors too; caller-owned arrays cannot change during construction.
    result = tuple(tuple(float(v) for v in g["color_to_rgb"](stop)) for stop in stops)
    if any(len(row) != 3 or not all(math.isfinite(v) and 0 <= v <= 1 for v in row) for row in result):
        raise ValueError(name + " colors must have finite RGB components in [0, 1]")
    return result


def _resolved_selector(obj, selector, offsets, budget, multiplier, *, scope_limit=None):
    """Use the public selector protocol, then retain exact original bytes."""
    result = []
    for span in itertools.islice(iter(obj.find_spans_by_selector(selector)), budget[0] + 1):
        if budget[0] == 0:
            raise ValueError("Text selectors exceed the 262145-range budget")
        if scope_limit is not None and len(result) == scope_limit:
            raise ValueError("Text scoped styles exceed the 4096-entry budget")
        start, end = (operator.index(index) for index in span)
        if not 0 <= start <= end < len(offsets):
            raise ValueError("Text style selectors must identify valid source character ranges")
        start, end = offsets[start], offsets[end]
        budget[0] -= 1
        budget[1] -= max(end - start, 1) * multiplier
        if budget[1] < 0:
            raise ValueError("Text style matching exceeds the 16777216-byte-work budget")
        result.append((start, end))
    return result


def _config_bool(value, name):
    if isinstance(value, bool):
        return value
    if isinstance(value, str) and value.lower() in ("true", "false"):
        return value.lower() == "true"
    raise ValueError(name + " must be true or false")


def _config_size(value, name, font_size):
    """Pango's numeric units and explicit point/relative sizes, without a font host."""
    if isinstance(value, bool):
        raise TypeError(name + " must be a Pango size or a point/percentage string")
    text = str(value).strip().lower()
    if text in ("larger", "smaller"):
        return ("relative", 1.2 if text == "larger" else 1 / 1.2)
    if text.endswith("%"):
        return ("relative", _number(text[:-1], name, positive=True) / 100)
    if text.endswith("pt"):
        return ("absolute", _number(text[:-2], name, positive=True) / font_size)
    if text in ("xx-small", "x-small", "small", "medium", "large", "x-large", "xx-large"):
        raise NotImplementedError(name + " uses a host-dependent named size; use points, Pango units or a percentage")
    units = _number(value, name, positive=True)
    if not units.is_integer():
        raise ValueError(name + " without pt or % must be an integer in 1024ths of a point")
    return ("absolute", units / 1024 / font_size)


def _config_features(value, name):
    # Scribe exposes one bundled-ligature switch, not arbitrary OpenType
    # feature selection. Admit the Reference's complete suppression recipe
    # and its all-enabled inverse; never silently ignore a partial setting.
    if not isinstance(value, str):
        raise TypeError(name + " must be an OpenType feature string")
    settings = {}
    for item in value.split(","):
        match = re.fullmatch(r"\s*(liga|dlig|clig|hlig)\s*=\s*([01])\s*", item)
        if match is None or match[1] in settings:
            raise NotImplementedError(name + " supports only a complete, uniform liga/dlig/clig/hlig setting")
        settings[match[1]] = match[2] == "1"
    if len(settings) != 4 or len(set(settings.values())) != 1:
        raise NotImplementedError(name + " supports only a complete, uniform liga/dlig/clig/hlig setting")
    return not settings["liga"]


def _config_attributes(g, config, name, font_size, *, global_scope=False):
    """Normalize only attributes represented by Scribe's native typed styles."""
    fields, layout = {}, {}
    for key, value in _map({}, config, name).items():
        if not isinstance(key, str):
            raise TypeError(name + " attribute names must be strings")
        key = key.lower()
        label = name + " attribute " + repr(key)
        if isinstance(value, str) and len(value.encode("utf-8")) > 1024:
            raise ValueError(label + " exceeds 1024 UTF-8 bytes")
        if key in ("foreground", "fgcolor", "color"):
            if isinstance(value, str) and value.startswith("#") and len(value) == 9:
                raise NotImplementedError(label + " does not support a foreground alpha channel; use RGB")
            color = tuple(float(v) for v in g["color_to_rgb"](value))
            if len(color) != 3 or any(not math.isfinite(v) or not 0 <= v <= 1 for v in color):
                raise ValueError(label + " must contain finite RGB channels in [0, 1]")
            fields["color"] = color
        elif key in ("font_family", "face"):
            if not isinstance(value, str):
                raise TypeError(label + " must be a font family name")
            fields["family"] = value
        elif key in ("font_style", "style"):
            normalized = str(value).lower()
            if normalized not in ("normal", "italic", "oblique"):
                raise ValueError(label + " must be normal, italic or oblique")
            fields["italic"] = normalized != "normal"
        elif key in ("font_weight", "weight"):
            normalized = str(value).lower()
            if normalized not in ("normal", "bold", "400", "700"):
                raise NotImplementedError(label + " supports the bundled normal (400) and bold (700) faces")
            fields["bold"] = normalized in ("bold", "700")
        elif key == "underline":
            normalized = str(value).lower()
            if normalized not in ("none", "single"):
                raise NotImplementedError(label + " supports none or single")
            fields["underline"] = normalized == "single"
        elif key == "strikethrough":
            fields["strike"] = _config_bool(value, label)
        elif key in ("font_size", "size"):
            fields["size"] = _config_size(value, label, font_size)
        elif key == "line_height" and global_scope:
            height = _number(value, label, positive=True)
            if height < 1024:
                layout["line_height"] = ("relative", height)
            elif height.is_integer():
                layout["line_height"] = ("absolute", height / 1024 / font_size)
            else:
                raise ValueError(label + " absolute lengths must be integer Pango units")
        elif key == "font_features" and global_scope:
            layout["disable_ligatures"] = _config_features(value, label)
        else:
            raise NotImplementedError(label + " is not supported by native text attributes")
    return fields, layout


def text_recipe(g, obj, source):
    """Compile the current public fields before publishing a new glyph family."""
    from .string_lifecycle import typesetting_value
    size = len(source.encode("utf-8"))
    if size > _MAX_BYTES:
        raise ValueError("Text source exceeds 262144 bytes")
    # Code owns a compatibility default after ordinary native family resolution.
    font = obj.font if isinstance(obj, g["Code"]) else typesetting_value(g, obj, "text", "font")
    if not isinstance(font, str):
        raise TypeError("Text font must be a family name")
    alignment = obj.alignment.upper() if isinstance(obj.alignment, str) else None
    if alignment not in ("", "LEFT", "CENTER", "RIGHT"):
        raise ValueError("Text alignment must be LEFT, CENTER or RIGHT")
    maps = {name: _map({}, getattr(obj, name), name)
            for name in ("t2c", "t2f", "t2s", "t2w", "t2g")}
    if any(not isinstance(value, str) for value in maps["t2f"].values()):
        raise TypeError("t2f values must be font family names")
    maps["t2g"] = {key: _stops(g, value, "t2g") for key, value in maps["t2g"].items()}
    stop_count = sum(len(stops) for stops in maps["t2g"].values())
    if stop_count > _MAX_ITEMS:
        raise ValueError("Text gradients exceed 4096 total stops")
    gradient = None if obj.gradient is None else _stops(g, obj.gradient, "gradient")
    count = sum(len(maps[name]) for name in ("t2f", "t2s", "t2w", "t2g"))
    if size * max(count + stop_count, 1) > _MAX_STYLE_WORK:
        raise ValueError("Text style matching exceeds the 16777216-byte-work budget")
    options = dict(font=font,
                   font_size=_number(obj.font_size, "Text font_size", positive=True),
                   bold=_style_flag(obj.weight, "Text weight", "BOLD"),
                   italic=_style_flag(obj.slant, "Text slant", "ITALIC"),
                   alignment=alignment or "LEFT",
                   line_spacing=1. if obj.lsh is None else _number(obj.lsh, "Text line spacing", positive=True),
                   justify=bool(obj.justify), indent=_number(obj.indent, "Text indent"),
                   disable_ligatures=bool(obj.disable_ligatures))
    global_style, layout = _config_attributes(
        g, obj.global_config, "Text global_config", options["font_size"], global_scope=True)
    local_configs = _map({}, obj.local_configs, "Text local_configs")
    local_styles = [(selector, _config_attributes(g, config, "Text local_configs", options["font_size"])[0])
                    for selector, config in local_configs.items()]
    if size * sum(max(len(fields), 1) for _, fields in local_styles) > _MAX_STYLE_WORK:
        raise ValueError("Text style matching exceeds the 16777216-byte-work budget")
    options["global_style"] = global_style
    options.update(layout)
    if obj.line_width is not None:
        options["line_width"] = _number(obj.line_width, "Text line_width", positive=True)
    if isinstance(obj, g["Code"]):
        code_options = vars(obj).get("_fmn_code_layout")
        language, theme = code_options if code_options is not None else (obj.language, obj.code_style)
        _validate_code_names(language, theme)
        options["code_language"], options["code_style"] = language, theme
        options["font"] = _code_family(g, font)
    offsets = [0]
    for character in source:
        offsets.append(offsets[-1] + len(character.encode("utf-8")))
    budget = [_MAX_BYTES + 1, _MAX_STYLE_WORK]
    previous_source = obj.string
    # Authored selector overrides must see the new source even during a live
    # rebuild. Restore the old published source if validation/layout fails.
    obj.string = source
    try:
        scoped = []
        for name in ("t2f", "t2s", "t2w", "t2g"):
            entries = []
            for selector, value in maps[name].items():
                if name == "t2s":
                    value = _style_flag(value, name, "ITALIC")
                elif name == "t2w":
                    value = _style_flag(value, name, "BOLD")
                multiplier = 1 + len(value) if name == "t2g" else 1
                scoped_entry = bool(local_styles) and name != "t2g"
                ranges = _resolved_selector(
                    obj, selector, offsets, budget, multiplier,
                    scope_limit=_MAX_ITEMS - len(scoped) if scoped_entry else None)
                if scoped_entry:
                    # In the Reference these are configured spans preceding
                    # local_configs. Native scope nesting lets a local equal
                    # range override them without erasing inline markup.
                    field = {"t2f": "family", "t2s": "italic", "t2w": "bold"}[name]
                    scoped.extend((start, end, {field: value}) for start, end in ranges)
                else:
                    entries.append((ranges, value))
            options[name] = entries
        for selector, fields in local_styles:
            ranges = _resolved_selector(
                obj, selector, offsets, budget, max(len(fields), 1),
                scope_limit=_MAX_ITEMS - len(scoped))
            scoped.extend((start, end, fields.copy()) for start, end in ranges)
        options["scoped_styles"] = scoped
    finally:
        obj.string = previous_source
    return options, maps, gradient


def apply_text_colors(obj):
    """Run paint hooks after constructor or regeneration style initialization."""
    if obj.gradient:
        obj.set_color_by_gradient(*obj.gradient)
    obj.set_color_by_text_to_color_map(obj.t2c)


def _code_family(g, font):
    # Keep construction and live glyph rebuilds on the same native resolver.
    # A real family or project fallback wins before Code's compatibility default.
    available = g.get("_font_family_available")
    legacy_default = font == "" or (
        font == "Consolas" and not (callable(available) and available(font))
    )
    return "CM Typewriter" if legacy_default else font


def _validate_code_names(language, theme):
    if not isinstance(language, str) or not isinstance(theme, str):
        raise TypeError("Code language and code_style must be strings")
    if len(language.encode("utf-8")) > 1024 or len(theme.encode("utf-8")) > 1024:
        raise ValueError("Code language/style names exceed 1024 bytes")


def install_text_authoring(native):
    g = vars(native)
    if g.get("_FMN_TEXT_AUTHORING_INSTALLED", False):
        return
    Markup = g["MarkupText"]
    from .string_lifecycle import initialize_string, explicit_channel_colors
    previous = Markup.__init__
    signature = inspect.signature(previous)

    @wraps(previous)
    def initialize(self, *args, **kwargs):
        bound = signature.bind(self, *args, **kwargs)
        bound.apply_defaults()
        p = dict(bound.arguments)
        p.pop("self")
        style = explicit_channel_colors(p.pop("kwargs"))
        source = str(p["text"])
        if len(source.encode("utf-8")) > _MAX_BYTES:
            raise ValueError("Text source exceeds 262144 bytes")
        global_config = _map({}, p["global_config"], "Text global_config")
        local_configs = {selector: _map({}, config, "Text local_configs attributes")
                         for selector, config in _map({}, p["local_configs"], "Text local_configs").items()}
        maps = {name: _map(p[long], p[name], name) for name, long in (
            ("t2c", "text2color"), ("t2f", "text2font"), ("t2s", "text2slant"),
            ("t2w", "text2weight"), ("t2g", "text2gradient"),
        )}
        spacing = p["line_spacing_height"] if p["line_spacing_height"] is not None else p["lsh"]
        height = None if p["height"] is None else _number(p["height"], "Text height", positive=True)
        labelled = bool(style.pop("use_labelled_svg", False))
        centered = style.pop("should_center", True)
        path_string_config = dict(style.pop("path_string_config", None) or {})
        base_color = style.pop("base_color", "#FFFFFF")
        protect = style.pop("protect", ())
        g["_preflight_vmobject_style_kwargs"](style)
        self.text = self.string = source
        self.font_size, self.font = p["font_size"], p["font"]
        self._fmn_default_font = g["_typesetting_default"]("text", "font", "")
        self.weight, self.slant = p["weight"], p["slant"]
        self.alignment, self.line_width = p["alignment"], p["line_width"]
        self.justify, self.indent, self.lsh = p["justify"], p["indent"], spacing
        self.global_config, self.local_configs = global_config, local_configs
        self.disable_ligatures, self.isolate = p["disable_ligatures"], p["isolate"]
        self.gradient = None if p["gradient"] is None else _stops(g, p["gradient"], "gradient")
        self.use_labelled_svg, self.base_color, self.protect = labelled, base_color, protect
        self.path_string_config = path_string_config
        for name, value in maps.items():
            setattr(self, name, value)
        self._fmn_text_options = {}
        initialize_string(g, self, style)
        apply_text_colors(self)
        if centered:
            self.center()
        if height is not None:
            self.set_height(height)

    Markup.__init__ = initialize

    def get_part_by_text(self, selector, *args, **kwargs):
        # This is an alias of select_part, not a second selector. Forward the
        # occurrence index positionally or by keyword and retain authored
        # select_part overrides, including their optional extension keywords.
        return self.select_part(selector, *args, **kwargs)

    get_part_by_text.__qualname__ = Markup.__qualname__ + ".get_part_by_text"
    get_part_by_text.__module__ = Markup.__module__
    Markup.get_part_by_text = get_part_by_text
    _install_code(g)
    g["_FMN_TEXT_AUTHORING_INSTALLED"] = True


def _install_code(g):
    Code = g["Code"]
    previous = Code.__init__
    missing = object()

    @wraps(previous)
    def initialize(self, code, font="Consolas", font_size=24, lsh=1.0,
                   fill_color=None, stroke_color=None, language="python",
                   code_style="monokai", **kwargs):
        if not isinstance(font, str):
            raise TypeError("Code font must be a family name")
        _validate_code_names(language, code_style)
        native_font = _code_family(g, font)
        source = str(code)
        if fill_color is not None:
            kwargs["fill_color"] = fill_color
        if stroke_color is not None:
            kwargs["stroke_color"] = stroke_color
        attrs = vars(self)
        old = attrs.get("_fmn_code_layout", missing)
        attrs["_fmn_code_layout"] = (language, code_style)
        try:
            super(Code, self).__init__(source, font=native_font, font_size=font_size,
                                      lsh=lsh, **kwargs)
        finally:
            if old is missing:
                attrs.pop("_fmn_code_layout", None)
            else:
                attrs["_fmn_code_layout"] = old
        self.code, self.font, self.native_font = source, font, native_font
        self.language, self.code_style = language, code_style

    # Code is a StringMobject with one live family of glyphs. The earlier
    # scaffold duplicated all child records into the parent, double-rendering
    # translucent ink and leaving stale copies after selector-based edits.
    Code._hoist_descendant_records = False
    Code.__init__ = initialize
    Code.__doc__ = (
        "Syntax-highlighted literal source over native Scribe glyphs. "
        "The existing native highlighter supplies positional token colors; "
        "Code's legacy Consolas default selects the bundled CM Typewriter "
        "when no registered face or explicit family fallback resolves it. "
        "native_font records the family request sent to Scribe. Unknown languages use plain "
        "native text, and unsupported theme/font names refuse."
    )
