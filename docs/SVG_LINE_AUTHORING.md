# SVG and line authoring

`SVGMobject` now runs the ordinary `VMobject` initialization lifecycle before
calling its public `init_svg_mobject` and `mobjects_from_svg_string` factories.
Custom root record columns, geometry and hook-created decorations stay attached;
the returned shapes become the actual children. The default factory still uses
Chisel/Atlas's native XML, path and paint processing. No Python SVG parser or
source rewriting is involved.

```python
from manimlib import SVGMobject, StrokeArrow, UP

class WideAsset(SVGMobject):
    def mobjects_from_svg_string(self, source):
        return [part.stretch(1.5, 0)
                for part in super().mobjects_from_svg_string(source)]

class RaisedStrokeArrow(StrokeArrow):
    def init_points(self):
        super().init_points()
        self.shift(UP)
```

The SVG constructor keeps its existing source-resolution, y-flip, style and
centering/size finalization order. An explicit constructor style is applied
after authored assembly. The existing paint-role masks keep a stroke layer from
acquiring unintended fill during restyling. Calling `init_svg_mobject` again is
additive, including on scene-bound objects; it is not an implicit source reload
or replacement operation.

## Inherited SVG defaults

`svg_default` supplies inherited styles before the SVG's own attributes and CSS.
The seven accepted recipe keys are `color`, `opacity`, `fill_color`,
`fill_opacity`, `stroke_color`, `stroke_opacity`, and `stroke_width`. A partial
dictionary is sufficient; it is copied without changing the caller's input.
The general `color` and `opacity` values supply both channels, while a
channel-specific value takes precedence within the recipe.

```python
asset = SVGMobject(
    svg_string='<svg><rect width="8" height="5"/><circle cx="4" cy="2.5" '
               'r="1" fill="gold"/></svg>',
    svg_default={"color": "#88c0d0", "fill_opacity": 0.7, "stroke_width": 2},
    stroke_width=None,
)
```

Here the rectangle inherits the default fill and stroke; the circle's authored
gold fill wins over the default color. Authored root/group/shape styles and CSS
retain their ordinary cascade. Default channel opacity can be replaced by an
authored channel opacity; group opacity and `rgba()` paint alpha still multiply
the result. Explicit constructor styles apply after import. In particular,
`stroke_width=None` preserves imported/default widths, whereas the constructor's
ordinary `stroke_width=0` hides strokes.

The public `generate_config_style_dict()` hook runs once per native import at
assembly time, after source resolution. Its result is a dictionary of SVG
property strings: `fill`, `fill-opacity`, `stroke`, `stroke-opacity`, and
`stroke-width`, with at most five entries and 4,096 combined UTF-8 bytes. Native
SVG parsing validates these values, including `none`, `currentColor`, alpha and
length units. The same defaults reach detached parts, additive rebuilds, native
fill/dash layers, and size-aware curve refinement. Invalid defaults fail before
new geometry is installed; existing document admission limits still apply.

## Assembly and line lifecycle

The default assembler freezes a complete factory iterable before adoption.
It rejects reused roots, references to its own existing family, foreign scene
geometry, invalid types and nonfinite points. Shared descendants remain shared.
The limits are 65,536 parts/family members and 1,048,576 points. Failed factories
leave the previous family installed; arbitrary effects inside Python callbacks
are not rolled back. The separate `svgelements` object-model/parser exclusions
on direct SVG-path helper APIs are unchanged.

`StrokeArrow` now resolves endpoint mobjects and constructs cooperatively through
`Line`/`VMobject`, so data, point, uniform and color hooks run in normal MRO order.
Its native in-place builder supplies the tapered point run and width profile
without replacing custom record schemas or children. As before, `set_stroke`
resets the taper from current endpoints without a further buffer; default
`init_points` rebuilds from the original endpoint/buffer recipe. Copies do not
rerun initialization. Native column views stay live on same-size point writes;
resizing and nursery-to-Scene adoption retain their existing detachment rules.

Ordinary `Line` endpoint and arc regeneration also uses the existing in-place
native writer while detached, rather than replacing the whole nursery. This
preserves custom fields, children, saved state, updaters and view generations,
including when a line is copied into an `.animate` target. The native curve
builder, style-hook dispatch, renderer and animation clock are unchanged.

`svg_lifecycle.py` and `line_stroke_lifecycle.py` are installed-native acceptance
suites registered in `scripts/check_portal_runtime.sh`. They exercise real record
storage, native curves/paint and changing PNG frames at one/four threads against
independent geometry. These targeted cases do not establish whole-portal or
cross-platform certification.
