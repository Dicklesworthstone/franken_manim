# Complex-valued live readouts

The Python portal's `DecimalNumber` accepts finite real and complex values,
including NumPy complex scalars. Stock real/imaginary components use the existing
Rust number shelf; authored formatters and fonts use native Scribe glyph mobjects.
No additional font, TeX process, renderer, or animation clock is involved.

```python
from manimlib import *

class ComplexReadout(Scene):
    def construct(self):
        value = DecimalNumber(1 + 2j, color=BLUE, unit="V")
        self.add(value)
        self.play(ChangeDecimalToValue(value, -3j))
        self.play(ChangeDecimalToValue(value, 4))
```

`hide_zero_components_on_complex=True` hides exactly-zero components. Set it to
`False` to retain the full `0.00+2.00i` form. The imaginary component following a
real component always includes its sign; `include_sign` controls the first
component. Precision, comma grouping, zero padding and negative-zero suppression
follow the real-number contract independently for each component. Zero decimal
places truncate each displayed component toward zero, as real readouts do.

The `i` glyph is part of the numeric string. An optional ellipsis and user unit
follow it. Units remain native plain text: a leading `^` requests raised
alignment, not TeX interpretation. Use `unit="^°"`, not `unit=r"^\circ"`.
Background rectangles remain root records, with numeric glyphs as children.

`set_value`, `increment_value`, `ChangingDecimal`, `ChangeDecimalToValue`, and
`CountInFrom` can cross between real, imaginary and full-complex displays. Updates
retain the object identity, fixed edge, scaled font size and glyph style, and
replace the exact glyph list when a number becomes shorter. Nested animated
readouts remain descendants rather than acquiring duplicate scene draw roots.

Replacement geometry and style are prepared before updating the live receiver.
Non-finite components, invalid geometry settings, missing glyphs and exhausted
layout budgets therefore do not publish a new value alongside old glyphs. The
4,096-character budget covers the **combined** numeric string, ellipsis and unit,
not 4,096 characters independently for each component. Authored Python override
side effects are not rolled back.

Native Rust callers pass either an `f64` or an explicit `(real, imaginary)`
pair to `DecimalNumber::new`. Both front doors use the same native glyph
machinery; Python also retains its authored formatter and glyph hooks.

Acceptance coverage: `crates/fmn-python/tests/decimal_authoring.py`.

## Complex matrix cells and live equations

`Matrix`, `DecimalMatrix`, `IntegerMatrix` and `TexMatrix` accept complex
entries from lists, NumPy arrays or row iterators. Numeric cells are live
`DecimalNumber` objects, not a typeset Python representation of a complex
number. `IntegerMatrix` truncates each displayed component while retaining the
original complex value. Existing real-only native constructor paths are unchanged.

The base `Matrix` also accepts already-built `VMobject` cells without requiring
an `element_config` workaround: `Matrix([[Circle(), Square()], [Tex("x"), 1.25]])`
preserves each supplied mobject and its row/column aliases. Geometry is arranged
through the existing native composition path, not stringified or rebuilt as
scalar text. Cross-scene entries are still rejected before layout moves them.

```python
class ComplexCells(Scene):
    def construct(self):
        matrix = DecimalMatrix([[1 + 2j, -3j], [4, 5 - 6j]])
        self.add(matrix)
        self.play(ChangeDecimalToValue(matrix.get_entries()[0], -2j))
```

Bind authored source ink directly to a real or complex value with
`Tex.make_value_changeable(selector, value, **config)`. The selector is literal
source text, independent of the numeric value; it can name a symbol, a numeric
literal, or a complete expression.

```python
class LiveEquation(Scene):
    def construct(self):
        formula = Tex("z = a+b", color=RED).scale(2)
        value = formula.make_value_changeable("a+b", 1 + 2j)
        self.add(formula)
        self.play(ChangeDecimalToValue(value, -3j))
```

The returned `DecimalNumber` is the actual installed child. It retains the first
selected primitive's paint and is fitted to the selection's width and center.
It stays addressable as `formula.get_part_by_tex(r"\decimalmob")[0]` while its
value changes. Formatting comes from `DecimalNumber`: the selector's spelling
does not infer precision. Pass `num_decimal_places=` explicitly when needed.

`index=` selects one source occurrence, including negative indices.
`make_values_changeable(selector, value, **config)`, or
`make_value_changeable(..., replace_all=True)`, returns a `VGroup` of independent
readouts in source order. A missing single occurrence raises `IndexError`; a
missing all-occurrence selection returns an empty group. A matched occurrence
must own complete native ink. Cutting through a TeX command or selecting bytes
inside a command name is refused rather than leaving the source map inconsistent.
Overlapping selections or one macro argument expanded into multiple independent
positions are also refused.

Every initial value must be finite. All replacements are prepared before the
first live family splice, so a refused value, format, or source selection leaves
the formula's metadata and geometry unchanged. Existing `make_number_changeable`
continues to parse a real literal and infer its precision; its returned readout
also supports later complex updates.

Numeric animations keep matrix entries, row/column aliases, brackets and
top-level scene roots intact. Binding fits the existing selection and does not
re-typeset or reflow the surrounding equation. Matrix layout is established at
construction; changing a cell does not automatically reflow other cells or
resize brackets.

The Python fitting and rebuild path currently uses width, center and a fixed
edge. It does not retain arbitrary rotation or shear when binding or rebuilding
numeric glyphs. Apply such transforms after the last value update when a static
transformed readout is needed.

The native PNG integration test is
`crates/fmn-python/tests/complex_readouts_render.py`. It checks visible changes
in both a live formula and a matrix across six frames, thread-count equality,
and cancellation of a generation whose readout update fails.

## Authored formatters, glyphs, and fonts

`DecimalNumber`, `Integer`, and numeric matrix entries support native typography
through `text_config`, including bundled font families, bold/italic faces and
the native Text style maps. Pass the overall `font_size` to the readout itself,
not inside `text_config`. Unsupported font names and Pango-only settings remain
explicit errors; there is no system-font or external-typesetter fallback.

```python
value = DecimalNumber(
    1 + 2j, font_size=36,
    text_config={"font": "IBM Plex Sans", "weight": "BOLD"},
)

class ScientificReadout(DecimalNumber):
    def get_formatter(self, **kwargs):
        return "{:.2e}"
```

The actual glyphs follow `get_num_string`, `get_formatter`, and
`get_complex_formatter` overrides, rather than drawing an unrelated scalar
while reporting the custom string. Subclass methods, instance overrides and
later class replacements all remain live. A `char_to_mob` override receives
each character and must return a `VMobject`; templates are copied before layout,
so sharing a cached template or returning another scene's mobject does not move
the original. A template with no `font_size` attribute uses 48 as its nominal
size. The native number builder remains the unchanged path for stock readouts.

The readout's default `char_to_mob` uses native **literal** Text, including for
the imaginary unit and backslashes. BN-08's raised-unit marker and one-child
U+2026 ellipsis are preserved. The separately exported `char_to_cahced_mob`
utility retains its existing Reference-compatible cached Text/Tex dispatch.

Public precision, minimum width, sign, comma, spacing, ellipsis, unit and
background attributes share the native constructor's parameter storage. Edits
take effect at the next `set_value`/rebuild. Scaled font size, fixed-edge
placement and live glyph paint survive that rebuild, including when a glyph is
a nested Text/VGroup rather than one record-bearing leaf.

Custom strings use the same combined 4,096-character limit. Formatting,
conversion and styling finish on detached geometry before replacing the live
readout. A failed glyph callback leaves its prior value and geometry intact;
arbitrary side effects inside authored callbacks are not transactional.

## Runnable native scene

`demo/python/native_numeric_authoring.py` combines a live TeX readout, a bold
complex coefficient, a scientific-notation subclass and already-live geometric
matrix cells. It uses only the production portal, Scribe typography and native
scene/render/output pipeline:

```sh
fmn-python demo/python/native_numeric_authoring.py NativeNumericAuthoring \
    --format png_sequence --video_dir out/native-numeric-authoring
```

Use a fresh output directory: publication remains no-clobber. Native acceptance
covers frame-by-frame motion, installed CLI output, bound-cell adoption and
unchanged cell aliases. The example is a standard render, not a claim of
certified output from arbitrary Python callbacks.
