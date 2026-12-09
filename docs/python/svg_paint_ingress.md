# Importing editable SVG paint geometry

`SVGMobject` now uses the checked native paint importer for both file inputs and
`svg_string`. The public class, import paths, constructor signature, authored
subclass dispatch, native record/view ownership, and scene clock are unchanged.

```python
from manimlib import *

source = '''<svg>
  <path fill="blue" fill-rule="evenodd"
        d="M0 0H10V10H0Z M2 2H8V8H2Z"/>
  <path fill="none" stroke="yellow" stroke-dasharray="2 1 4 1"
        d="M12 1Q17 12 22 1"/>
</svg>'''
figure = SVGMobject(svg_string=source, width=8, stroke_width=None)
# In a Scene:
# self.play(FadeIn(figure))
# self.play(figure.animate.rotate(.2).fade(.5))
```

`stroke_width=None` retains SVG widths; the familiar constructor default remains
zero. A later `set_stroke(width=...)` reveals the already prepared dash geometry.
The example in `demo/python/imported_svg_paints.py` needs no external assets.

## Embedded stylesheets

User SVGs can also keep their embedded CSS. The shared native document processor
resolves `<style>` rules before building shapes, so the Python portal and native
Rust importer produce the same editable paints:

```python
source = '''<svg width="12" height="8">
  <path class="panel" d="M1 1H7V7H1Z M2 2H6V6H2Z"/>
  <path id="accent" class="hot" style="fill:green;fill-opacity:.5"
        d="M8 1H11V4H8Z"/>
  <style>
    .panel { fill:#4263eb; fill-rule:evenodd }
    #accent.hot { fill:rgba(255,64,32,.5) !important }
  </style>
</svg>'''
figure = SVGMobject(svg_string=source, width=8, stroke_width=None)
```

The panel retains its hole. The accent is orange with a quarter-opacity fill:
its important rule overrides the ordinary inline green, and paint alpha and
`fill-opacity` multiply independently.

Supported selectors are element types (`path`), universal (`*`), classes
(`.panel`), IDs (`#accent`), compounds (`path.panel.hot`, `#accent.hot`), descendants (`.layer path`),
direct children (`.layer > path`), and comma-separated lists. Identifiers use unescaped ASCII letters, digits,
underscores and hyphens with CSS identifier starting rules. Class names match
complete whitespace-separated words and remain case sensitive. CSS comments,
CDATA sections and predefined/numeric XML character references are accepted.
Comments between selector tokens preserve their token boundaries.

Rules apply in document order, including sheets in `defs` and sheets placed
after the geometry they style. Only matching arms of a selector list contribute
specificity. Presentation attributes precede stylesheet declarations, including
universal rules; inline declarations have greater specificity than ordinary
rules. Importance is considered first, and equal priorities use the last
declaration. The cascade follows the author-style ordering in
[SVG styling](https://www.w3.org/TR/SVG2/styling.html) and the
[CSS cascade](https://www.w3.org/TR/CSS2/cascade.html).

The existing paint/stroke property subset also supports `inherit`, `initial`
and `unset`. Inherited `currentColor` resolves against the child's computed
color, including its alpha. A group with `visibility:hidden` can contain a
child that restores `visibility:visible`; `display:none` suppresses its entire
subtree. A winning opacity is applied once per element before the documented
group-opacity fold. This remains a flattening of group compositing: overlapping
children do not acquire a separate off-screen browser opacity group.

Stylesheets need no retained CSS runtime or new native record fields. The
resolved colors, opacities, widths, fill rules and dash patterns flow into the
same native geometry and animation APIs as presentation attributes. `use`
instances match their original element's type, ID and classes and inherit from
their instance host. Selectors can match groups inside the referenced subtree.
Each instance starts a fresh selector ancestry, including nested uses.

Conditional media, alternate/scoped sheets, external stylesheets and XML
stylesheet processing instructions are refused. The supported media value is
unconditional `all` (or an omitted/empty attribute); the supported type is
`text/css`. At-rules, sibling combinators, attribute selectors,
pseudo selectors, CSS escapes, variables and unsupported sheet properties have
named errors. `clip-path` and `clip-rule` use the same cascade for the filled-vector
clipping subset described below. Masks, filters and paint servers retain their
named refusals when expressed through CSS as well. Unrelated unknown properties
in legacy inline `style` attributes keep their earlier documented ignored
behavior; embedded rules use the stricter property admission.

## Filled sets and strokes

Before this integration, the document processor accepted `fill-rule="evenodd"`
and dash attributes but the mobject consumer ignored them. Same-direction inner
contours could lose their holes, and dashed paths rendered as solid strokes.

Even-odd filled sets now pass through **Chisel's existing bounded boolean kernel**,
which emits consistently oriented native fill geometry. Nested holes, intersecting
contours, and coincident contour cancellation use that one geometry authority.
Stroke geometry retains the original curves independently: canceling duplicate
filled contours must not erase their authored strokes.

Dash intervals use **Chisel's true arc-length table**, not control-polygon length
or equally weighted curve indices. Odd-length lists repeat to form an even list;
positive and negative offsets select the initial phase; each authored move starts
a new pattern. Zero-length gaps merge adjacent painted intervals, and a dash that
crosses a closed contour's seam is joined rather than acquiring two extra caps.
The all-zero list is solid. Zero-length *painted* dash entries currently produce a
named refusal because native dot-cap support is not yet connected to this importer.

Each pointful authored SVG shape becomes a top-level native child, followed by
its expanded marker shapes in paint order. Ordinary nonzero, solid shapes retain their original flat path.
An even-odd or dashed shape instead contains a fill layer followed by stroke
layers. Empty or initially hidden roles remain present so later styling cannot
silently restore a solid path or double-wound fill.

The ordinary color, opacity, RGBA-array and style APIs respect these layer roles,
including calls through an enclosing `VGroup` and through animation targets.
Copies, pickle and scene checkpoints preserve the roles. As with ordinary
`VMobject`, `set_opacity` assigns channel alphas, while `fade` scales existing
alphas; use `fade` for relative fading that leaves originally unpainted channels
unpainted. As with other native
mobjects, explicit low-level record edits can alter the underlying geometry and
paint data; role metadata is not a restriction on writable record views.

## Clipping filled vector artwork

Same-document `clipPath` references can crop filled paths and basic shapes,
including complete groups and `use` instances. Imported clipping becomes ordinary
editable native fill geometry, so subsequent transforms, copies, styling and
animations do not need an SVG renderer or a retained clipping object:

```python
source = '''<svg width="12" height="8">
  <defs>
    <clipPath id="window">
      <rect x="1" y="1" width="10" height="6"/>
    </clipPath>
  </defs>
  <g clip-path="url(#window)">
    <path fill="#4263eb" d="M0 0H12V8H0Z"/>
    <path fill="#ff4020" fill-rule="evenodd"
          d="M0 0H12V8H0Z M4 2H8V6H4Z"/>
  </g>
</svg>'''
figure = SVGMobject(svg_string=source, width=8, stroke_width=None)
```

The default `clipPathUnits="userSpaceOnUse"` places the clipping geometry in the
referencing element's coordinate system. The clip definition's `transform` and
its children's transforms apply there, followed by the complete host transform.
A clipped `use` includes its `x` and `y` placement. The admitted units in this
version are `userSpaceOnUse`; `objectBoundingBox` has the named refusal
`clipPath objectBoundingBox units`.

Children of a clipping definition contribute their filled silhouettes. Their
sets are unioned individually, so overlapping children cannot cancel each other
through opposite windings or acquire extra opacity. `fill`, `stroke`, stroke
width, markers and opacity do not change that silhouette. `clip-rule` determines
holes within each child and inherits from the definition's original DOM ancestry;
it is independent of the child's `fill-rule` and the referencing host's paint.
The clip definition can contain the admitted basic shapes and paths, or a `use`
that directly references one such shape. Groups, text and indirect `use` chains
inside a clip definition have named refusals.

Embedded CSS and inline styles can set `clip-path` and `clip-rule`, including
`inherit`, `initial`, `unset` and `!important`. `clip-path` is not an inherited
property: an enclosing group clips its completed descendants as a scope. A clip
on an individual definition child intersects that child's silhouette before the
children are unioned; a clip on the `clipPath` intersects the completed union.
Nested host clips then intersect those results. Definition ancestors supply
ordinary inherited properties and selector ancestry, but their own clipping does
not apply to the referenced definition.

Hidden clip children do not contribute: `display:none` excludes a child's
subtree, while a child can restore inherited `visibility:hidden` with
`visibility:visible`. A referenced `clipPath` remains usable when its own display
or a definition ancestor's display is `none`. An empty clipping region removes
all of the host scope's geometry. These filled-set and inheritance rules follow
[SVG clipping](https://www.w3.org/TR/SVG11/masking.html#ClippingPaths) and
[CSS Masking's SVG clipping paths](https://www.w3.org/TR/css-masking-1/#svg-clipping-paths).

This feature currently clips filled vectors. A nonempty clip applied to any
declared stroke has the named refusal `clip-path stroke surfaces`, including
strokes with zero width or opacity and strokes wholly inside the region. Clipping
a stroke correctly requires its painted surface, caps and joins; preserving a
clipped centerline would change the imported geometry when it is restyled. The
exact empty-region case removes strokes too. General clipping does not enable
masks, filters, gradient paints or external resources. Missing or wrong-kind clip
targets, reference cycles and external URLs produce checked import errors; this
is the importer's strict admission policy, rather than a browser's recovery from
invalid references.

## Arrowheads and other markers

Imported diagrams can retain their SVG arrowheads and vertex decorations:

```python
source = '''<svg width="12" height="8">
  <defs>
    <marker id="arrow" markerUnits="userSpaceOnUse"
            markerWidth="2" markerHeight="2" refX="0" refY="0"
            orient="auto-start-reverse" overflow="visible">
      <path fill="context-stroke" d="M0 0L-1 -.5L-1 .5Z"/>
    </marker>
  </defs>
  <path fill="none" stroke="#4263eb" stroke-width=".1"
        marker-start="url(#arrow)" marker-end="url(#arrow)"
        d="M2 6C2 2 8 2 10 6"/>
</svg>'''
diagram = SVGMobject(svg_string=source, width=8, stroke_width=None)
```

Paths and basic shapes accept `marker-start`, `marker-mid`,
`marker-end` and the `marker` shorthand through presentation attributes, inline
styles and embedded CSS. The usual inheritance, specificity, source order and
`!important` rules apply. References must identify a same-document `marker`.
Unused marker definitions do not produce visible geometry.

Markers attach to authored path vertices. Cubic and elliptical-arc subdivision
does not create extra decorations. Start and end refer to the first and last
vertex of the complete path; intermediate vertices include subpath boundaries
and closed-contour endpoints. `orient="auto"` follows endpoint tangents and
bisects incoming and outgoing directions at intermediate vertices.
`auto-start-reverse` reverses only the start marker, allowing one arrowhead
definition to serve both ends. Fixed SVG angles are also accepted.
Basic shapes use their SVG equivalent-path vertices, including the four
quarter-ellipse vertices of a circle or ellipse. Zero-length segments search
for a usable direction within their current subpath, following the SVG 1.1
degenerate-direction rule; they do not borrow a direction from an unrelated
subpath. Exactly opposite incoming and outgoing tangents retain the incoming
direction.

`markerUnits="strokeWidth"` is the default; `userSpaceOnUse` gives dimensions
in the host path's coordinate system. Both follow the complete host transform.
Marker width and height default to 3. A marker's `viewBox`,
`preserveAspectRatio`, `refX` and `refY` determine its local mapping and anchor.
A zero-size marker paints nothing.

Ordinary paint properties inherit from the marker's original definition
ancestors. The host path's color does not replace that inheritance.
`context-fill` and `context-stroke` explicitly select the host's fill or stroke
paint, including intrinsic color alpha; the host's separate `fill-opacity` and
`stroke-opacity` do not become marker opacity. Host element opacity multiplies
the marker's local opacity under the processor's existing flattened group model.
As with other imported geometry, constructor style overrides apply after SVG
paint resolution.

Expanded markers become ordinary editable native shapes. They participate in
family transforms, animations, copying and native output with no retained SVG
renderer. They consume the document's existing reference-expansion, command,
point and CSS-work budgets. Reference cycles, missing targets, wrong target
kinds, external references and invalid geometry fail before a document is
published.

Marker overflow is explicit. The default `overflow="hidden"` is accepted when
the complete painted geometry stays inside the marker viewport, preserving the
original path. Filled geometry that crosses the viewport is intersected with
the viewport by the existing bounded boolean kernel. This happens before the
marker reference point, orientation, stroke-width units and host transform are
applied. Even-odd holes survive as consistently oriented native fill contours.
Curve conversion and clipping each receive half of the available local error
tolerance, after allowance for the final transform's rounding error.

Stroked geometry that requires clipping still has the named refusal
`marker overflow clipping`; a stroke needs its painted surface clipped, including
caps and joins. This also applies to initially transparent strokes, whose
authored roles remain editable. Use `overflow="visible"` when the decoration is
intended to extend outside its viewport. Marker viewport clipping does not add
masking, filters or gradient paint servers. General filled-vector `clipPath`
support is described above and has its own explicit stroke-surface limit.

Native callers can lower `SvgLimits.clip_limits`, a `BooleanLimits` budget
shared by every general clip and clipped marker in the complete document. Flattened segments,
intersection candidates, intersection events, face classification and output
segments all debit that aggregate budget; a repeated definition does not receive
a fresh allowance. Typed `SvgError::Clip` errors retain the underlying boolean
failure. Captured clip operands, temporary boolean results and final clipped
topology also consume the document's point budget, even when clipping adds
vertices. Clip references share the existing expansion, command and CSS-work
budgets. The nesting limit bounds the actual expanded group/use/marker/clipPath
traversal as well as the authored XML tree.

## Ownership and input boundaries

A filename is read once through the existing bounded native file reader. Authored
`file_name_to_svg_string` overrides still run after normal instance initialization;
rendered geometry uses the exact source stored in `svg_string`/`hash_seed`.

`mobjects_from_svg_string(source)` returns detached native shapes without replacing
the receiver's geometry, even when the receiver is already part of a Scene.
`init_svg_mobject()` prepares the stored source, then adds the built family, as the
Reference does: a second call appends a second family, and the call returns `None`
(Ledger row `same`). It is the raw document-space build operation, not an additional
constructor centering or size-normalization pass. Root identity and callbacks remain owned by the Scene.
Parse, admission and geometry-preparation errors occur before either operation
publishes replacement geometry.

The existing XML processor continues to enforce its byte, nesting, element,
command and expansion limits and to reject DOCTYPE, scripts, external references
and unsupported features by name. Embedded sheets additionally default to 4,096
selector entries (every arm of a comma list counts) and 16,777,216 units of
conservatively charged selector/declaration work. Comparisons account for class
and ID byte lengths and repeated `use` instances; caller-supplied `SvgLimits`
can lower either budget. Hidden shapes skip geometry refinement while still
visiting children that may restore visibility. Paint preparation adds document-wide limits of
1,048,576 native points, 4,096 dash pieces, 131,072 dash traversal steps and the
existing boolean work budgets. Dash extraction reserves its touched-curve output
before allocation, rather than copying a whole densely sampled path per dash.

## Scope and deliberate limits

This is not a browser SVG implementation. Even-odd fills use the existing boolean
flattening tolerance in resolved viewport units; strokes retain their quadratic
curves. Native round caps, joins, stroke-width conversion, lighting and compositing
remain the engine's look, not promises of exact browser rendering. The document
processor's scalar transform rule for widths/dash distances also remains in force:
nonuniformly transformed or sheared SVG dashes are interpreted in the resolved
native viewport metric, not an exact pre-transform SVG stroke metric. Ordinary
mobject transforms after import transform the already prepared geometry.

Gradients, patterns, masks, SVG text and other features outside the existing
parser's accepted subset retain their named refusals. No additional XML parser,
renderer, font engine, numerical solver, dependency, or external tool is added.

For native Rust consumers, use `fmn_library::svg::svg_mobject_with_paints` (bytes)
or `svg_document_with_paints` (an already resolved document), with optional
`SvgPaintOverrides`. Both return typed preparation errors. The older infallible
`svg_document_mobject` and its legacy `svg_mobject` wrapper remain flat-path
adapters for existing internal drawing builders; they are not substitutes for
the checked user-document ingress.
