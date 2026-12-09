# Native text and syntax-highlighted code

`Text` and `MarkupText` use Scribe's bundled fonts, style maps, shaping and
paragraph layout. There is no Pango, SVG intermediate, font discovery, external
LaTeX process or Python glyph renderer. `Text` treats its input literally;
`MarkupText` retains the supported native markup parser.

```python
heading = Text("Native typography", font="IBM Plex Sans", weight="BOLD")
body = Text(
    "Selective style\nwithout source rewriting",
    font="Computer Modern",
    t2w={"Selective": "BOLD"},
    t2s={"style": "ITALIC"},
    t2f={"source": "CM Typewriter"},
    t2g={"rewriting": [BLUE, GREEN]},
    alignment="LEFT",
    lsh=1.3,
)
```

## Register a project font

Use the family name stored inside the font when constructing text. The path
can be relative to the working directory, and its filename can differ from
the family name.

```python
from manimlib import MarkupText, Text
from manimlib.mobject.svg.text_mobject import register_font

with register_font("assets/AcmeBook-Regular.ttf"):
    title = Text("Opening credits", font="Acme Book")
    label = MarkupText('<span font_family="Acme Book">Chapter one</span>')
```

The context makes one standalone face available to native text builders on
the current thread. Built glyphs keep their outlines after the context exits.
The same file can be registered in overlapping contexts. A different file
claiming an active family, or a file using a bundled family name or alias,
raises an error. Each registered family currently supplies a single face
for all weights and slants. Certified renders record the font bytes as a
file input and verify their digest before publication.

## Declare project font substitutions

A project can keep authored family names such as `Consolas` and `Roboto` in
its scene source while explicitly selecting available replacements. Put the
map in the configuration file passed with `--config_file`:

```yaml
text:
  family_fallbacks:
    Consolas: CM Typewriter
    Roboto: IBM Plex Sans
    Arial: IBM Plex Sans
```

The shared native resolver applies this map to whole-object fonts, markup
`font_family`, `t2f`, supported global/local text configuration, and `Code`.
A real loaded family or genuine bundled alias always wins. Targets must
directly name a family already loaded when the map is admitted; another
substitution cannot supply a target. Nothing scans host fonts or downloads
font files.

Python's rendering front door installs the map before importing the scene
module and restores the previous rules after the source scope ends, including
failed imports. Registrations created or released during that scope keep
their normal lifetimes. Existing text retains its own native font snapshot
and geometry. The existing certified-mode refusal for `--config_file` still
applies; this option does not extend the portal's certified config contract.

Maps follow ordinary configuration-layer merging. Use
`family_fallbacks: null` to clear inherited rules. The default configuration
has no substitutions. A partial source configuration that omits this field
preserves any explicitly installed enclosing native rules. A malformed map
is rejected in full: names are limited
to 256 UTF-8 bytes each, at most 256 rules and 64 KiB of authored name bytes.
Normalized duplicate requests, control characters, missing targets and
substitution chains are errors. Declaring a family replacement does not add
glyph coverage to its target.

Native Rust callers can use `TextConfig.family_fallbacks` for a render or
`FontBook::with_family_fallbacks` / `set_family_fallbacks` on their own book.
The native render configuration records the declared map in its effective
configuration identity.

## Font and style contract

The bundled text families are **Computer Modern**, **IBM Plex Sans**, and
**CM Typewriter**, including the native FontBook's documented aliases. Unknown
families without a declared substitution fail by name; the system does not
silently find a replacement in the host's font directories. Supported weight/slant names are `NORMAL`/`BOLD` and
`NORMAL`/`ITALIC`, case-insensitively. Other weight/slant names currently refuse.

Whole-object font/weight/slant establish inherited character style. Inner
markup and local maps override them. Closing tags restore the inherited style;
`<tt>` selects the native typewriter face even inside an explicit base family.
No synthetic tags are inserted to do this: the stored string and UTF-8 glyph
spans still refer to the exact original input.

`t2f`, `t2s`, `t2w`, and `t2g` currently accept **literal source-string keys**.
Their long forms are `text2font`, `text2slant`, `text2weight`, and
`text2gradient`. As in the pinned constructor implementation, a nonempty long
form takes precedence over its short alias. The existing `t2c`/`text2color`
selector machinery continues to support its native Unicode/regex/span rules.
A whole-object `gradient` is applied after construction, and the `t2c` map is
applied last. Explicit VMobject style arguments keep their usual post-build
precedence. Supported native `global_config` and `local_configs` attributes
share this resolver and source-span model; arbitrary Pango attributes remain
named refusals. See [BN-05](../behavior_notes/BN-05-native-text-typesetting.md#authored-global-and-local-text-configuration)
for the supported attributes and scope precedence.

`alignment` accepts `LEFT`, `CENTER` and `RIGHT`; an empty value preserves the
existing native left-aligned default. `lsh`/`line_spacing_height` is a positive
baseline-spacing multiplier, not an ink-height scale. `line_width` and `indent`
use the existing native layout's em units; `height` is a final scene-space
scale. Wrapping, justification and optional ligatures use the same native
layout as Rust `Text`. These are native typography semantics, not a claim of
pixel equivalence with Pango on arbitrary installed system fonts.

## Code uses positional native highlighting

```python
code = Code(
    "fn next(x: i32) { return x + 1; }",
    language="rust", code_style="monokai", font_size=32,
)
self.add(code)
code.get_part_by_text("next").set_color(YELLOW)
```

The existing native `franken_markdown` highlighter supplies token colors by
source position. A keyword's spelling inside an identifier, string or comment
does not acquire the keyword's color. The Code string remains the original
source, not generated markup; ordinary selectors, copies, reveals and string
matching keep those native spans.

The legacy Code-only `font="Consolas"` selection uses **CM Typewriter** when
Consolas is unavailable and no declared substitution resolves it. A genuine
loaded Consolas face or an explicit project rule takes precedence, including
when Code rebuilds its glyphs. `code.font` retains the authored name. This
compatibility default does not install Consolas or create a general Text rule.
Pass a bundled family to select it explicitly.

`default`, `friendly` and `colorful` map to the owned light palette; `monokai`,
`vim`, `one-dark`, `dracula` and `material` map to the owned dark palette. These
are native palette mappings, not byte-identical Pygments themes. Unknown themes
refuse. Language names pass to the native highlighter; its unknown-language
behavior is explicitly plain text. No Python lexer or subprocess is invoked.

Code shares the text layout's font, face, spacing, alignment and style options.
Native token fills take precedence over local native gradient maps on colored
tokens; a whole-object gradient or final `t2c` selectors can override those
fills. Code has one live glyph family and an empty parent point table, like
Text. The previous scaffold's copied parent outlines are no longer drawn over
its children: translucent ink and later selector edits therefore have one
source of rendered geometry. Use `get_all_points()` for complete Code geometry.

## Bounds and validation

Text/code source is limited to 262,144 UTF-8 bytes. Style maps and gradient stop
collections are bounded at 4,096 entries/stops; native literal style matching
is limited to 16,777,216 byte-work units. Coordinates, sizes and colors are
validated before the native glyph family is installed. Unsupported features
fail instead of emitting blank text or success-shaped placeholders.

`crates/fmn-python/tests/text_authoring.py` and `code_authoring.py` exercise the
installed native bridge, including original spans, fonts, inherited styles,
real pixel comparisons and one/four-thread replay. They do not establish full
cross-platform font parity or whole-project certification.

### Discretionary word wrapping

Mark a possible break inside a word with a soft hyphen (U+00AD) or a
zero-width space (U+200B). Both the greedy and least-badness breakers
measure the visible hyphen when choosing a line ending. A zero-width
space adds a break opportunity without painting a separator. These
markers add no interword space during justification.

```python
label = Text("electro\u00admagnetism", line_width=6)
```

The displayed hyphen inherits the marker's style and original source range.
Unused markers leave no selectable glyph of their own.
