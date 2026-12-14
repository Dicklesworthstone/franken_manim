//! The SVG document processor (§7.6, fm-6nm): user SVGs, hardened, with an
//! explicit accept/reject matrix.
//!
//! This is the substrate `SVGMobject` builds on — a real document processor
//! that displaces the Reference's `svgelements` dependency. Scope is USER
//! SVGs: with dvisvgm gone there are no TeX-output quirks to replicate, so
//! this is a clean, hardened importer for untrusted input (§16.5, R14).
//!
//! The output is the parsed + resolved *document*: a viewport, the optional
//! `viewBox`, and a flat list of [`SvgShape`]s — each a [`QuadPath`] in
//! viewport user-space coordinates (the full transform cascade and the
//! `viewBox` mapping already applied, z = 0) with a resolved [`SvgStyle`]
//! record attached. A consumer in fmn-library later builds VMobjects from
//! these records; nothing here knows about mobjects.
//!
//! # The accept/reject matrix
//!
//! Every SVG feature is either implemented, refused with a *named* error, or
//! explicitly ignored. Nothing is silently dropped.
//!
//! | Feature                                            | Decision |
//! |----------------------------------------------------|----------|
//! | `svg` (root and nested viewports)                  | accepted; nested `overflow` clipping is NOT applied |
//! | `g`, `a` (fragment hrefs only), `defs` | accepted |
//! | `symbol` | rendered only on `use`; instance dimensions, viewBox, aspect ratio, refX/refY and inherited style are applied; viewport overflow clipping is not applied |
//! | `use` (fragment hrefs only)                        | accepted, under `max_use_expansions` with cycle detection ([`SvgError::Cycle`]) |
//! | `path` — M/L/H/V/C/S/Q/T/A/Z, relative + absolute  | accepted; cubics use [`crate::cubic`], elliptical arcs use error-bounded tangent quadratics |
//! | `rect` (incl. `rx`/`ry`), `circle`, `ellipse`, `line`, `polyline`, `polygon` | accepted |
//! | `viewBox`, `preserveAspectRatio` (all aligns, meet/slice, `none`) | accepted |
//! | Units `px pt pc mm cm in %` (+ unitless)           | accepted (`em`/`ex` are outside the subset → [`SvgError::Malformed`]) |
//! | `transform`: matrix/translate/scale/rotate/skewX/skewY | accepted, composed in document order |
//! | Presentation attributes + the `style` attribute    | accepted for the cascaded subset below |
//! | Embedded `style` sheets; type, `*`, `.class`, `#id`, compound, child and descendant selectors and comma lists | accepted, with specificity, source order and `!important` |
//! | `fill`, `stroke`: `none`, hex, `rgb[a()]`, named colors, `currentColor`, `transparent` (→ alpha 0) | accepted |
//! | `fill-opacity`, `stroke-opacity`, `opacity` (multiplied down groups — a documented flattening of group-opacity compositing) | accepted |
//! | `fill-rule` (nonzero/evenodd), stroke cap/join/miterlimit, dasharray/dashoffset | accepted |
//! | `display:none`, `visibility`                       | accepted; hidden descendants can restore `visibility:visible` |
//! | `color`                                            | accepted (feeds `currentColor`) |
//! | `clip-path` and `clipPath` | accepted for bounded filled-vector `userSpaceOnUse` clips; transformed child silhouettes union, nested clips intersect; objectBoundingBox and general stroke-surface clipping are named refusals |
//! | `mask` attributes and elements                     | **rejected** — `"mask"` |
//! | `linearGradient`/`radialGradient`/`meshgradient`, and `fill`/`stroke` `url(#…)` resolving to one | **rejected** — `"gradient"` |
//! | `pattern`/`hatch`, and `url(#…)` resolving to one  | **rejected** — `"pattern"` |
//! | `filter` attributes and filter primitives          | **rejected** — `"filter"` |
//! | `marker-start`/`mid`/`end`, `marker` shorthand and definitions | accepted; authored vertices, automatic/explicit orientation, units, reference points, viewBox and context paints; bounded expansion |
//! | Marker viewport overflow | `visible` accepted; default `hidden` clips filled paths under shared Chisel budgets and preserves contained paths; strokes that require clipping receive a named `"marker overflow clipping"` refusal |
//! | CSS sibling combinators, attribute/pseudo selectors, escapes, at-rules, conditional media, external stylesheets | **rejected** — [`SvgError::UnsupportedFeature`] naming the CSS feature |
//! | `text`/`tspan`/`textPath`, `image`, `foreignObject`, `script`, `animate*`/`set`/`mpath`, `switch`, `view`, fonts, audio/video, and any other element | **rejected** — [`SvgError::UnsupportedFeature`] naming the element |
//! | `title`, `desc`, `metadata`                        | ignored (non-rendering metadata) |
//! | XML comments, non-stylesheet processing instructions, `xmlns*` attributes | ignored; style text accepts CDATA and predefined/numeric entities |
//! | DOCTYPE (any, case-insensitive)                    | **rejected** — [`SvgError::DoctypeRefused`]; entity bombs are refused by construction |
//! | entities: `amp lt gt quot apos` + numeric `&#N;`/`&#xN;` | accepted; any other name → [`SvgError::UnknownEntity`] |
//! | any non-fragment `href` (http/https/file/data/…)   | **rejected** — [`SvgError::ExternalRef`]; there are no remote references of any kind |
//!
//! CSS identifiers use unescaped ASCII names. Sheets are collected in document
//! order before rendering, including sheets in `defs` or after a shape. Unknown
//! sheet properties are refused; unrelated unknown inline properties retain
//! their documented ignored behavior, but inline filter/mask properties are
//! refused just like their presentation attributes. Text outside
//! `style` is ignored. Text layout, raster images, scripting, animation, and paint
//! servers remain outside the subset. The cubic→quadratic tolerance
//! is measured in the resulting viewport: every element divides it by a
//! conservative bound on its full affine cascade's maximum stretch before
//! calling the shared converter. Magnification, skew and `use` expansion
//! therefore cannot magnify the conversion error beyond the stated bound.
//! `stroke-width`/dash lengths are rescaled by `sqrt|det|` of the cascaded
//! affine, a documented flattening choice, per the matrix.
//!
//! # Security posture (§16.5, R14)
//!
//! This parses untrusted input. Therefore: budgets are declared before any
//! allocation ([`SvgLimits`]); DOCTYPE is refused by name, so there are no
//! custom entities and no entity-expansion attacks; every coordinate is
//! validated finite ([`SvgError::NonFinite`]); nesting depth, element count,
//! path-command count, shared `use`/marker expansion and marker-clipping work are
//! all bounded; and the only
//! references are same-document `#fragment`s. Every failure is a typed
//! [`SvgError`] — this module never panics on any byte stream.

use std::collections::HashMap;

use fmn_core::color::Srgb;
use fmn_core::types::Vec3;

use crate::{FillRule, GeomError, QuadPath, cubic, repair_projected_path_handles, scalar};

#[path = "svg/clipping.rs"]
mod clipping;
#[path = "svg/marker_path.rs"]
mod marker_path;
#[path = "svg/markers.rs"]
mod markers;

use marker_path::{MarkerPosition, MarkerSite, marker_sites_for_polyline};

/// The cubic→quadratic conversion tolerance for SVG ingress, in resulting
/// viewport user units: the G0-2 tolerance applied to SVG's px-scaled space.
/// Consumers that later resize geometry should supply the corresponding
/// viewport tolerance through [`crate::SvgDocument::parse_with_tolerance`].
pub const DEFAULT_SVG_TOLERANCE: f64 = cubic::DEFAULT_TOLERANCE_PX;

// ------------------------------------------------------------------ errors

/// Why byte input could not become a [`crate::SvgDocument`]. Every variant is a
/// named refusal; the parser never panics on any byte stream.
#[derive(Debug, Clone, PartialEq)]
pub enum SvgError {
    /// The input is not UTF-8.
    NotUtf8 {
        /// Byte offset of the first invalid UTF-8 sequence.
        offset: usize,
    },
    /// The input exceeds the byte budget (checked before any allocation).
    TooLarge {
        /// The input size in bytes.
        bytes: usize,
        /// The configured budget.
        limit: usize,
    },
    /// Caller-supplied inherited styles exceeded their independent budget or
    /// used an unknown or repeated property.
    InvalidStyleDefaults {
        /// What is wrong with the defaults, before document processing.
        message: String,
    },
    /// The XML or an attribute value is not well-formed. `line` is the
    /// 1-based line of the offending construct (attribute errors report
    /// their element's line).
    Malformed {
        /// 1-based line number.
        line: usize,
        /// What is wrong.
        message: String,
    },
    /// A DOCTYPE declaration was found. DOCTYPE is refused by name, so no
    /// DOCTYPE-defined entities exist at all.
    DoctypeRefused {
        /// 1-based line number.
        line: usize,
    },
    /// An entity reference that is not one of the five predefined XML
    /// entities or a numeric character reference.
    UnknownEntity {
        /// 1-based line number.
        line: usize,
        /// The entity name as written (without `&`/`;`).
        name: String,
    },
    /// A non-fragment reference (`http:`, `https:`, `file:`, `data:`, …).
    /// There are no remote references of any kind.
    ExternalRef {
        /// 1-based line number.
        line: usize,
        /// The reference as written.
        reference: String,
    },
    /// The element nesting depth exceeded the budget.
    TooDeep {
        /// The depth that was attempted (root is depth 1).
        depth: usize,
        /// The configured budget.
        limit: usize,
    },
    /// The element count exceeded the budget.
    TooManyElements {
        /// The configured budget.
        limit: usize,
    },
    /// The path-command count (across the whole document) exceeded the
    /// budget.
    TooManyCommands {
        /// The configured budget.
        limit: usize,
    },
    /// Derived path points across the document exceeded the output budget.
    /// Subdivision and repeated `use` instances count toward this budget.
    TooManyPoints {
        /// The configured budget.
        limit: usize,
    },
    /// The shared `use`/marker expansion count exceeded the budget.
    TooManyUseExpansions {
        /// The configured budget.
        limit: usize,
    },
    /// Embedded CSS selector lists exceeded their declared entry budget.
    TooManyCssRules {
        /// The configured budget, counting every selector in a comma list.
        limit: usize,
    },
    /// CSS matching or declaration processing exceeded its work budget.
    TooMuchCssWork {
        /// The configured byte-comparison/declaration work budget.
        limit: usize,
    },
    /// A coordinate or scalar parsed to a non-finite value (`nan`, `inf`,
    /// overflowing exponent) or a transform produced one.
    NonFinite {
        /// 1-based line number.
        line: usize,
        /// What was being parsed (`"width"`, `"path data"`, …).
        context: &'static str,
    },
    /// A feature outside the accept matrix was used. See the module docs.
    UnsupportedFeature {
        /// 1-based line number.
        line: usize,
        /// The feature: `"clip-path"`, `"mask"`, `"gradient"`, `"pattern"`,
        /// `"filter"`, `"marker"`, or an element name.
        feature: String,
    },
    /// A `use`, marker or clipping reference cycle (`#a` → … → `#a`).
    Cycle {
        /// The id that closed the cycle.
        id: String,
    },
    /// A `use`, marker, clipping or paint-server reference to an unknown id.
    MissingReference {
        /// 1-based line number.
        line: usize,
        /// The missing id.
        id: String,
    },
    /// The geometry kernel refused (a converter budget, the shared-anchor
    /// invariant).
    Geometry {
        /// The kernel error.
        source: GeomError,
    },
    /// Bounded SVG filled-set clipping was refused by Chisel.
    Clip {
        /// 1-based line of the clipping definition.
        line: usize,
        /// The original work-budget, numeric-domain or topology diagnostic.
        source: crate::BooleanError,
    },
}

fn malformed(line: usize, message: impl Into<String>) -> SvgError {
    SvgError::Malformed {
        line,
        message: message.into(),
    }
}

fn geom(source: GeomError) -> SvgError {
    SvgError::Geometry { source }
}

impl std::fmt::Display for SvgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotUtf8 { offset } => {
                write!(
                    f,
                    "input is not UTF-8 (first invalid byte at offset {offset})"
                )
            }
            Self::TooLarge { bytes, limit } => {
                write!(f, "input is {bytes} bytes, over the {limit}-byte budget")
            }
            Self::InvalidStyleDefaults { message } => {
                write!(f, "invalid SVG style defaults: {message}")
            }
            Self::Malformed { line, message } => write!(f, "line {line}: {message}"),
            Self::DoctypeRefused { line } => write!(
                f,
                "line {line}: DOCTYPE is refused (no DOCTYPE-defined entities exist)"
            ),
            Self::UnknownEntity { line, name } => write!(
                f,
                "line {line}: entity `&{name};` is not a predefined or numeric entity"
            ),
            Self::ExternalRef { line, reference } => write!(
                f,
                "line {line}: external reference {reference:?} refused \
                 (only same-document #fragment references are accepted)"
            ),
            Self::TooDeep { depth, limit } => {
                write!(
                    f,
                    "element nesting depth {depth} exceeds the budget of {limit}"
                )
            }
            Self::TooManyElements { limit } => {
                write!(f, "element budget of {limit} exceeded")
            }
            Self::TooManyCommands { limit } => {
                write!(f, "path-command budget of {limit} exceeded")
            }
            Self::TooManyPoints { limit } => {
                write!(f, "SVG output-point budget of {limit} exceeded")
            }
            Self::TooManyUseExpansions { limit } => {
                write!(f, "use-expansion budget of {limit} exceeded")
            }
            Self::TooManyCssRules { limit } => {
                write!(f, "CSS selector budget of {limit} exceeded")
            }
            Self::TooMuchCssWork { limit } => {
                write!(
                    f,
                    "CSS matching/declaration work budget of {limit} exceeded"
                )
            }
            Self::NonFinite { line, context } => {
                write!(f, "line {line}: {context} is not a finite number")
            }
            Self::UnsupportedFeature { line, feature } => {
                write!(f, "line {line}: unsupported SVG feature: {feature}")
            }
            Self::Cycle { id } => write!(f, "use reference cycle through `#{id}`"),
            Self::MissingReference { line, id } => {
                write!(f, "line {line}: reference to unknown id `#{id}`")
            }
            Self::Geometry { source } => write!(f, "geometry kernel refused: {source}"),
            Self::Clip { line, source } => {
                write!(f, "line {line}: SVG clipping refused: {source}")
            }
        }
    }
}

impl std::error::Error for SvgError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Geometry { source } => Some(source),
            Self::Clip { source, .. } => Some(source),
            _ => None,
        }
    }
}

// ------------------------------------------------------------------ limits

/// Resource budgets for the SVG processor, declared before any allocation
/// (§16.5, R14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SvgLimits {
    /// Maximum input size. Default 1 MiB — generous for any real icon or
    /// figure, far too small for a decompression-style bomb.
    pub max_bytes: usize,
    /// Maximum original and expanded element nesting depth (root is depth 1),
    /// including use/marker/clipPath references. Default 32.
    pub max_depth: usize,
    /// Maximum path-data commands across the whole document (implicit
    /// repetitions count). Default `1 << 20`.
    pub max_path_commands: usize,
    /// Maximum live derived path points, including subdivision, instances and
    /// temporary clipping geometry. Default `1 << 20`.
    pub max_output_points: usize,
    /// Maximum combined `use`, marker and clipPath expansions in the document.
    /// Default 1024.
    pub max_use_expansions: usize,
    /// Maximum element count. Default `1 << 16`.
    pub max_elements: usize,
    /// Maximum compound selectors across all embedded CSS rule lists. Default 4096.
    pub max_css_rules: usize,
    /// Maximum CSS matching/declaration work, charged conservatively for
    /// compared bytes and visited declarations, including `use`/marker expansions.
    /// Default `1 << 24`.
    pub max_css_match_work: usize,
    /// Aggregate clipping work across every clipPath and marker viewport in
    /// the document. Uses Chisel's declared boolean limits by default.
    pub clip_limits: crate::BooleanLimits,
}

impl Default for SvgLimits {
    fn default() -> Self {
        Self {
            max_bytes: 1 << 20,
            max_depth: 32,
            max_path_commands: 1 << 20,
            max_output_points: 1 << 20,
            max_use_expansions: 1024,
            max_elements: 1 << 16,
            max_css_rules: 4096,
            max_css_match_work: 1 << 24,
            clip_limits: crate::BooleanLimits::DEFAULT,
        }
    }
}

// ------------------------------------------------------------------ output

/// A paint value. Gradients and patterns are rejected by name (see the
/// module's accept/reject matrix), so the only accepted paint is a flat
/// color; `None` on the style field is SVG `none`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Paint {
    /// A flat sRGB color.
    Color(Srgb),
}

/// Stroke line caps (SVG `stroke-linecap`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineCap {
    /// Butt cap (the default).
    Butt,
    /// Round cap.
    Round,
    /// Square cap.
    Square,
}

impl std::fmt::Display for LineCap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Butt => write!(f, "butt"),
            Self::Round => write!(f, "round"),
            Self::Square => write!(f, "square"),
        }
    }
}

/// Stroke line joins (SVG `stroke-linejoin`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineJoin {
    /// Miter join (the default).
    Miter,
    /// Round join.
    Round,
    /// Bevel join.
    Bevel,
}

impl std::fmt::Display for LineJoin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Miter => write!(f, "miter"),
            Self::Round => write!(f, "round"),
            Self::Bevel => write!(f, "bevel"),
        }
    }
}

/// A fully resolved style record for one shape, after the
/// presentation-attribute + embedded/inline CSS cascade and group-opacity
/// folding. Opacities are clamped to [0, 1] per the SVG spec.
#[derive(Debug, Clone, PartialEq)]
pub struct SvgStyle {
    /// The fill paint (`None` = SVG `none`). Default: black.
    pub fill: Option<Paint>,
    /// `fill-opacity` (the `transparent` keyword folds its zero alpha here).
    pub fill_opacity: f64,
    /// `fill-rule`.
    pub fill_rule: FillRule,
    /// The stroke paint (`None` = SVG `none`, the default).
    pub stroke: Option<Paint>,
    /// `stroke-width` in viewport units, rescaled by `sqrt|det|` of the
    /// cascaded affine (see the module docs).
    pub stroke_width: f64,
    /// `stroke-opacity`.
    pub stroke_opacity: f64,
    /// `stroke-linecap`.
    pub line_cap: LineCap,
    /// `stroke-linejoin`.
    pub line_join: LineJoin,
    /// `stroke-miterlimit`.
    pub miter_limit: f64,
    /// `stroke-dasharray` (empty = solid), rescaled like `stroke_width`.
    pub stroke_dasharray: Vec<f64>,
    /// `stroke-dashoffset`, rescaled like `stroke_width`.
    pub stroke_dashoffset: f64,
    /// Element `opacity` multiplied down through ancestor groups (the
    /// documented flattening of group compositing).
    pub opacity: f64,
}

/// One shape of the resolved document: the geometry in viewport user-space
/// coordinates (transform cascade and viewBox mapping applied, z = 0) plus
/// its resolved style.
#[derive(Debug, Clone, PartialEq)]
pub struct SvgShape {
    /// The outline. Subpath breaks use the shared-anchor null-curve
    /// encoding; fill semantics come from [`SvgStyle::fill_rule`].
    pub path: QuadPath,
    /// The resolved style record.
    pub style: SvgStyle,
    /// The element the shape came from.
    pub kind: SvgShapeKind,
}

/// An embedded PNG placed by an affine map from the unit square.
///
/// The caller validates and bounds the PNG and numeric fields. `bounds` may
/// extend beyond the unit square to carry texture-border texels; a nested SVG
/// viewport clips those texels to the original image quad. This export model
/// does not extend the importer's admitted SVG subset.
#[derive(Debug, Clone, PartialEq)]
pub struct SvgEmbeddedImage {
    /// Complete PNG bytes, embedded without an external resource reference.
    pub png: Vec<u8>,
    /// SVG matrix coefficients `[a, b, c, d, e, f]`.
    pub transform: [f64; 6],
    /// Image opacity in `[0, 1]`, independent of the PNG's alpha channel.
    pub opacity: f64,
    /// PNG rectangle `[x, y, width, height]` in unit-square coordinates.
    pub bounds: [f64; 4],
}

/// One item in a mixed SVG painter sequence.
#[derive(Debug, Clone, PartialEq)]
pub enum SvgElement {
    /// A native path with resolved flat paint.
    Shape(SvgShape),
    /// An original raster asset in an otherwise vector document.
    Image(SvgEmbeddedImage),
}

/// The SVG element a shape came from, which decides the class the
/// Reference's SVGMobject builds for it (svg_mobject.py `mobjects_from_svg`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SvgShapeKind {
    /// `<path>`: a `VMobjectFromSVGPath`.
    Path,
    /// `<rect>` with square corners: a `Rectangle`.
    Rect,
    /// `<rect>` with positive `rx` and `ry`: a `RoundedRectangle`.
    RoundedRect,
    /// `<circle>`: a `Circle`.
    Circle,
    /// `<ellipse>`: a `Circle` stretched to its radii.
    Ellipse,
    /// `<line>`: a `Line`.
    Line,
    /// `<polyline>`: a `Polyline`.
    Polyline,
    /// `<polygon>`: a `Polygon`.
    Polygon,
}

impl SvgShapeKind {
    /// The element's name: `path`, `rect`, `rounded_rect`, `circle`,
    /// `ellipse`, `line`, `polyline` or `polygon`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Rect => "rect",
            Self::RoundedRect => "rounded_rect",
            Self::Circle => "circle",
            Self::Ellipse => "ellipse",
            Self::Line => "line",
            Self::Polyline => "polyline",
            Self::Polygon => "polygon",
        }
    }
}

/// A parsed + resolved SVG document.
#[derive(Debug, Clone, PartialEq)]
pub struct SvgDocument {
    /// Viewport width in px (root `width` resolved, or the viewBox width,
    /// or the 300×150 replaced-element default).
    pub width: f64,
    /// Viewport height in px.
    pub height: f64,
    /// The root `viewBox` `(min_x, min_y, width, height)`, if declared.
    pub view_box: Option<[f64; 4]>,
    /// The flattened shapes, in document order.
    pub shapes: Vec<SvgShape>,
}

impl SvgDocument {
    /// Parse SVG bytes under the default budgets.
    pub fn parse(bytes: &[u8]) -> Result<Self, SvgError> {
        Self::parse_with_limits(bytes, &SvgLimits::default())
    }

    /// Parse SVG bytes under explicit budgets (the untrusted-input path).
    pub fn parse_with_limits(bytes: &[u8], limits: &SvgLimits) -> Result<Self, SvgError> {
        Self::parse_with_tolerance(bytes, limits, DEFAULT_SVG_TOLERANCE)
    }

    /// Parse with caller-supplied inherited paint defaults. Authored root,
    /// group, element and CSS declarations retain their ordinary precedence.
    pub fn parse_with_defaults(
        bytes: &[u8],
        defaults: &SvgStyleDefaults,
    ) -> Result<Self, SvgError> {
        Self::parse_with_limits_and_defaults(bytes, &SvgLimits::default(), defaults)
    }

    /// Parse with inherited paint defaults and explicit document budgets.
    pub fn parse_with_limits_and_defaults(
        bytes: &[u8],
        limits: &SvgLimits,
        defaults: &SvgStyleDefaults,
    ) -> Result<Self, SvgError> {
        Self::parse_with_tolerance_and_defaults(bytes, limits, DEFAULT_SVG_TOLERANCE, defaults)
    }

    /// Parse under explicit budgets and a cubic-reduction error bound in
    /// resulting viewport coordinates, after all document transforms.
    ///
    /// The tolerance must be positive and finite. Later caller scaling is
    /// outside the document: for a known final scale `s`, use the desired
    /// final-space tolerance divided by `abs(s)`. Primitive circle/ellipse
    /// arc density remains the separate BN-09 contract.
    pub fn parse_with_tolerance(
        bytes: &[u8],
        limits: &SvgLimits,
        tolerance: f64,
    ) -> Result<Self, SvgError> {
        Self::parse_with_tolerance_and_defaults(
            bytes,
            limits,
            tolerance,
            &SvgStyleDefaults::default(),
        )
    }

    /// Parse with inherited paint defaults, explicit document budgets, and a
    /// cubic and elliptical-arc error bound in resolved viewport coordinates.
    pub fn parse_with_tolerance_and_defaults(
        bytes: &[u8],
        limits: &SvgLimits,
        tolerance: f64,
        defaults: &SvgStyleDefaults,
    ) -> Result<Self, SvgError> {
        if bytes.len() > limits.max_bytes {
            return Err(SvgError::TooLarge {
                bytes: bytes.len(),
                limit: limits.max_bytes,
            });
        }
        if !tolerance.is_finite() || tolerance <= 0.0 {
            return Err(geom(GeomError::InvalidTolerance));
        }
        let text = std::str::from_utf8(bytes).map_err(|e| SvgError::NotUtf8 {
            offset: e.valid_up_to(),
        })?;
        let root = build_tree(text, limits)?;
        Interpreter::new(limits, &root, tolerance).document(&root, defaults)
    }
}

// ------------------------------------------------------------------ affine

/// A 2D affine `x' = a·x + c·y + e`, `y' = b·x + d·y + f`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Affine {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
}

impl Affine {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    fn translate(tx: f64, ty: f64) -> Self {
        Self {
            e: tx,
            f: ty,
            ..Self::IDENTITY
        }
    }

    fn scale(sx: f64, sy: f64) -> Self {
        Self {
            a: sx,
            d: sy,
            ..Self::IDENTITY
        }
    }

    fn rotate(degrees: f64) -> Self {
        let radians = degrees.to_radians();
        let (sin, cos) = (scalar::sin(radians), scalar::cos(radians));
        Self {
            a: cos,
            b: sin,
            c: -sin,
            d: cos,
            e: 0.0,
            f: 0.0,
        }
    }

    fn skew_x(degrees: f64) -> Self {
        Self {
            c: scalar::tan(degrees.to_radians()),
            ..Self::IDENTITY
        }
    }

    fn skew_y(degrees: f64) -> Self {
        Self {
            b: scalar::tan(degrees.to_radians()),
            ..Self::IDENTITY
        }
    }

    /// `self ∘ next`: apply `next` first, then `self`.
    fn then(self, next: Self) -> Self {
        Self {
            a: self.a * next.a + self.c * next.b,
            b: self.b * next.a + self.d * next.b,
            c: self.a * next.c + self.c * next.d,
            d: self.b * next.c + self.d * next.d,
            e: self.a * next.e + self.c * next.f + self.e,
            f: self.b * next.e + self.d * next.f + self.f,
        }
    }

    fn apply(self, x: f64, y: f64) -> (f64, f64) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    fn determinant(self) -> f64 {
        self.a * self.d - self.b * self.c
    }

    /// Preserve ordinary emission bits, but do not mistake an overflowing or
    /// underflowing determinant for a unit stroke scale. Normalizing each column
    /// separately also handles very different horizontal and vertical scales.
    fn stroke_scale(self, line: usize) -> Result<f64, SvgError> {
        let determinant = self.determinant();
        let scale = if determinant.is_finite() && determinant != 0.0 {
            determinant.abs().sqrt()
        } else {
            let x = self.a.abs().max(self.b.abs());
            let y = self.c.abs().max(self.d.abs());
            if x == 0.0 || y == 0.0 {
                0.0
            } else {
                let normalized = (self.a / x) * (self.d / y) - (self.b / x) * (self.c / y);
                x.sqrt() * y.sqrt() * normalized.abs().sqrt()
            }
        };
        if !scale.is_finite() {
            return Err(SvgError::NonFinite {
                line,
                context: "transformed stroke scale",
            });
        }
        // Retain the document processor's existing collapsed-map policy.
        Ok(if scale > 0.0 { scale } else { 1.0 })
    }

    fn is_finite(self) -> bool {
        [self.a, self.b, self.c, self.d, self.e, self.f]
            .iter()
            .all(|v| v.is_finite())
    }

    /// For a 2x2 matrix, the largest singular value is
    /// `(hypot(a+d, b-c) + hypot(a-d, b+c)) / 2`. Scale the inputs first to
    /// avoid overflow, and round the result outwards. Diagonal maps have an
    /// exact maximum stretch, preserving identity/translation conversions.
    fn maximum_stretch(self, line: usize) -> Result<f64, SvgError> {
        if !self.is_finite() {
            return Err(SvgError::NonFinite {
                line,
                context: "transform cascade",
            });
        }
        Ok(if self.b == 0.0 && self.c == 0.0 {
            self.a.abs().max(self.d.abs())
        } else {
            let magnitude = self
                .a
                .abs()
                .max(self.b.abs())
                .max(self.c.abs())
                .max(self.d.abs());
            let a = self.a / magnitude;
            let b = self.b / magnitude;
            let c = self.c / magnitude;
            let d = self.d / magnitude;
            let first = ((a + d) * (a + d) + (b - c) * (b - c)).sqrt();
            let second = ((a - d) * (a - d) + (b + c) * (b + c)).sqrt();
            magnitude * (0.5 * first + 0.5 * second) * (1.0 + 16.0 * f64::EPSILON)
        })
    }

    /// Keep the established source-unit precision for successful imports.
    fn local_tolerance(self, viewport_tolerance: f64, line: usize) -> Result<f64, SvgError> {
        let stretch = self.maximum_stretch(line)?;
        // Never coarsen existing small/identity geometry. A collapsed map
        // needs no tighter bound; an unrepresentable bound refuses by name.
        // A nonidentity affine also rounds when its controls are published.
        // Reserve half the viewport budget for that separate operation; emit
        // checks the corresponding absolute bound before publishing points.
        let budget = if self == Self::IDENTITY {
            viewport_tolerance
        } else {
            0.5 * viewport_tolerance
        };
        let tolerance = budget / stretch.max(1.0);
        if tolerance == 0.0 || !tolerance.is_finite() {
            return Err(geom(GeomError::ToleranceUnreachable { needed: usize::MAX }));
        }
        Ok(tolerance)
    }

    /// A second, still viewport-bounded attempt for a previously refused path.
    /// Minification can make representable source-coordinate error invisible
    /// in the output. It must cover both axes, including shear, and reserve the
    /// same half-budget for the separately checked published affine controls.
    fn minified_tolerance(
        self,
        viewport_tolerance: f64,
        line: usize,
    ) -> Result<Option<f64>, SvgError> {
        let stretch = self.maximum_stretch(line)?;
        if !stretch.is_finite() || !(0.0 < stretch && stretch < 1.0) {
            return Ok(None);
        }
        let magnitude = self
            .a
            .abs()
            .max(self.b.abs())
            .max(self.c.abs())
            .max(self.d.abs());
        let determinant = (self.a / magnitude) * (self.d / magnitude)
            - (self.b / magnitude) * (self.c / magnitude);
        if determinant == 0.0 {
            // A collapsed transform does not justify discarding an authored
            // curve that could not be represented by the ordinary parser.
            return Ok(None);
        }
        // The extra outward ulp also covers a subnormal stretch estimate.
        // Round the quotient inwards, including a finite cap when division
        // overflows, so a retry cannot spend more than its viewport budget.
        let tolerance = (0.5 * viewport_tolerance / stretch.next_up())
            .min(f64::MAX)
            .next_down();
        Ok((tolerance > 0.0).then_some(tolerance))
    }

    /// Outward bound on the two multiply/add coordinate evaluations. The
    /// absolute-term sum handles cancellation and large translations, which
    /// a maximum-stretch bound alone cannot cover. Identity is exact.
    fn rounding_guard(self, point: Vec3) -> f64 {
        if self == Self::IDENTITY {
            return 0.0;
        }
        let magnitude = (self.a * point[0]).abs()
            + (self.c * point[1]).abs()
            + self.e.abs()
            + (self.b * point[0]).abs()
            + (self.d * point[1]).abs()
            + self.f.abs();
        32.0 * f64::EPSILON * magnitude + 8.0 * f64::from_bits(1)
    }
}

// -------------------------------------------------------------- tokenizer

/// XML name characters: the ASCII subset of the XML Name production. This
/// covers the element/attribute/id names SVGs in the wild use; anything
/// else is malformed (a documented subset choice).
fn is_name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b':'
}

fn is_name_char(b: u8) -> bool {
    is_name_start(b) || b.is_ascii_digit() || b == b'-' || b == b'.'
}

/// The local part of a possibly prefixed name (`xlink:href` → `href`).
fn local_name(name: &str) -> &str {
    match name.rfind(':') {
        Some(i) => &name[i + 1..],
        None => name,
    }
}

/// A markup token. Character data is borrowed until the tree builder decides
/// whether it belongs to an embedded stylesheet; other text needs no allocation.
#[derive(Debug)]
enum Lexeme<'a> {
    Start {
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
        line: usize,
    },
    End {
        name: String,
        line: usize,
    },
    Text {
        raw: &'a str,
        decode_entities: bool,
        line: usize,
    },
}

/// A byte-level XML tokenizer over the UTF-8-checked input. Line numbers
/// advance incrementally (counting `\n` in consumed spans), so tokenization
/// is O(n) even for adversarial inputs.
struct Lexer<'a> {
    text: &'a str,
    pos: usize,
    line: usize,
}

impl<'a> Lexer<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            pos: 0,
            line: 1,
        }
    }

    /// Advance to `to`, counting newlines in the consumed span.
    fn advance(&mut self, to: usize) {
        debug_assert!(to >= self.pos);
        self.line += self.text.as_bytes()[self.pos..to]
            .iter()
            .filter(|&&b| b == b'\n')
            .count();
        self.pos = to;
    }

    /// Decode the predefined + numeric entities in an attribute value.
    /// Output size is bounded by the input: every entity decodes to at most
    /// one scalar value (≤ 4 bytes) from ≥ 3 source bytes.
    fn decode_entities(raw: &str, line: usize) -> Result<String, SvgError> {
        if !raw.contains('&') {
            return Ok(raw.to_owned());
        }
        let mut out = String::with_capacity(raw.len());
        let mut rest = raw;
        while let Some(amp) = rest.find('&') {
            out.push_str(&rest[..amp]);
            let after = &rest[amp + 1..];
            let semi = after.find(';').ok_or_else(|| {
                malformed(line, "unterminated entity reference in attribute value")
            })?;
            let body = &after[..semi];
            if body.is_empty()
                || body.len() > 32
                || !body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'#')
            {
                return Err(malformed(
                    line,
                    "invalid entity reference in attribute value",
                ));
            }
            match body {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if body.starts_with("#x") || body.starts_with("#X") => {
                    let digits = &body[2..];
                    let value = u32::from_str_radix(digits, 16)
                        .map_err(|_| malformed(line, "malformed numeric character reference"))?;
                    push_char(&mut out, value, line)?;
                }
                _ if body.starts_with('#') => {
                    let digits = &body[1..];
                    let value = digits
                        .parse::<u32>()
                        .map_err(|_| malformed(line, "malformed numeric character reference"))?;
                    push_char(&mut out, value, line)?;
                }
                _ => {
                    return Err(SvgError::UnknownEntity {
                        line,
                        name: body.to_owned(),
                    });
                }
            }
            rest = &after[semi + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }

    fn next_lexeme(&mut self) -> Result<Option<Lexeme<'a>>, SvgError> {
        loop {
            if self.pos == self.text.len() {
                return Ok(None);
            }
            let lt = self.text[self.pos..]
                .find('<')
                .map_or(self.text.len(), |off| self.pos + off);
            if lt > self.pos {
                let raw = &self.text[self.pos..lt];
                let line = self.line;
                self.advance(lt);
                return Ok(Some(Lexeme::Text {
                    raw,
                    decode_entities: true,
                    line,
                }));
            }
            let start_line = self.line;
            let rest = &self.text[self.pos..];
            let rbytes = rest.as_bytes();
            if rest.starts_with("<!--") {
                return match rest.find("-->") {
                    Some(end) => {
                        self.advance(self.pos + end + 3);
                        continue;
                    }
                    None => Err(malformed(start_line, "unterminated comment")),
                };
            }
            if rest.starts_with("<![CDATA[") {
                return match rest.find("]]>") {
                    Some(end) => {
                        let raw = &rest[9..end];
                        self.advance(self.pos + end + 3);
                        Ok(Some(Lexeme::Text {
                            raw,
                            decode_entities: false,
                            line: start_line,
                        }))
                    }
                    None => Err(malformed(start_line, "unterminated CDATA section")),
                };
            }
            if rbytes.get(1) == Some(&b'!') {
                if rbytes
                    .get(..9)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"<!doctype"))
                {
                    return Err(SvgError::DoctypeRefused { line: start_line });
                }
                return Err(malformed(
                    start_line,
                    "unsupported markup declaration (only elements, comments, \
                     CDATA, and processing instructions are accepted)",
                ));
            }
            if let Some(instruction) = rest.strip_prefix("<?") {
                let target = instruction
                    .split(|ch: char| ch.is_ascii_whitespace() || ch == '?')
                    .next()
                    .unwrap_or("");
                if target.eq_ignore_ascii_case("xml-stylesheet") {
                    return Err(unsupported(start_line, "external stylesheet"));
                }
                return match rest.find("?>") {
                    Some(end) => {
                        self.advance(self.pos + end + 2);
                        continue;
                    }
                    None => Err(malformed(start_line, "unterminated processing instruction")),
                };
            }
            if rest.starts_with("</") {
                let mut i = 2;
                let name_start = i;
                while i < rbytes.len() && is_name_char(rbytes[i]) {
                    i += 1;
                }
                if i == name_start {
                    return Err(malformed(start_line, "end tag with no name"));
                }
                let name = rest[name_start..i].to_owned();
                while i < rbytes.len() && rbytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if rbytes.get(i) != Some(&b'>') {
                    return Err(malformed(start_line, "malformed end tag"));
                }
                self.advance(self.pos + i + 1);
                return Ok(Some(Lexeme::End {
                    name,
                    line: start_line,
                }));
            }
            // Start tag.
            if rbytes.get(1).is_none_or(|b| !is_name_start(*b)) {
                return Err(malformed(start_line, "malformed start tag"));
            }
            let mut i = 1;
            let name_start = i;
            while i < rbytes.len() && is_name_char(rbytes[i]) {
                i += 1;
            }
            let name = rest[name_start..i].to_owned();
            let mut attrs: Vec<(String, String)> = Vec::new();
            let self_closing = loop {
                while i < rbytes.len() && rbytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                match rbytes.get(i) {
                    None => return Err(malformed(start_line, "unterminated start tag")),
                    Some(b'>') => {
                        i += 1;
                        break false;
                    }
                    Some(b'/') => {
                        if rbytes.get(i + 1) != Some(&b'>') {
                            return Err(malformed(start_line, "malformed self-closing tag"));
                        }
                        i += 2;
                        break true;
                    }
                    Some(&b) if is_name_start(b) => {
                        let attr_start = i;
                        while i < rbytes.len() && is_name_char(rbytes[i]) {
                            i += 1;
                        }
                        let attr_name = &rest[attr_start..i];
                        while i < rbytes.len() && rbytes[i].is_ascii_whitespace() {
                            i += 1;
                        }
                        if rbytes.get(i) != Some(&b'=') {
                            return Err(malformed(
                                start_line,
                                format!("attribute `{attr_name}` has no `=`"),
                            ));
                        }
                        i += 1;
                        while i < rbytes.len() && rbytes[i].is_ascii_whitespace() {
                            i += 1;
                        }
                        let quote = match rbytes.get(i) {
                            Some(&q @ (b'"' | b'\'')) => q,
                            _ => {
                                return Err(malformed(
                                    start_line,
                                    format!("attribute `{attr_name}` value must be quoted"),
                                ));
                            }
                        };
                        i += 1;
                        let value_start = i;
                        while i < rbytes.len() && rbytes[i] != quote {
                            i += 1;
                        }
                        if i >= rbytes.len() {
                            return Err(malformed(start_line, "unterminated attribute value"));
                        }
                        if attrs.iter().any(|(n, _)| n == attr_name) {
                            return Err(malformed(
                                start_line,
                                format!("duplicate attribute `{attr_name}`"),
                            ));
                        }
                        let value = Self::decode_entities(&rest[value_start..i], start_line)?;
                        attrs.push((attr_name.to_owned(), value));
                        i += 1;
                    }
                    Some(_) => {
                        return Err(malformed(start_line, "malformed attribute in start tag"));
                    }
                }
            };
            self.advance(self.pos + i);
            let attrs = attrs
                .into_iter()
                .filter(|(n, _)| n != "xmlns" && !n.starts_with("xmlns:"))
                .collect();
            return Ok(Some(Lexeme::Start {
                name,
                attrs,
                self_closing,
                line: start_line,
            }));
        }
    }
}

/// Push a numeric character reference, rejecting non-scalars and the C0
/// controls XML forbids (tab/LF/CR excepted).
fn push_char(out: &mut String, value: u32, line: usize) -> Result<(), SvgError> {
    let ch = char::from_u32(value)
        .ok_or_else(|| malformed(line, "numeric character reference is not a Unicode scalar"))?;
    if (ch as u32) < 0x20 && ch != '\t' && ch != '\n' && ch != '\r' {
        return Err(malformed(line, "control character in character reference"));
    }
    out.push(ch);
    Ok(())
}

// ---------------------------------------------------------------- the tree

/// A parsed XML element. Names keep any namespace prefix; every consumer
/// matches on [`local_name`].
#[derive(Debug)]
struct Element {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<Element>,
    /// Only `<style>` keeps character data; allocation stays input-bounded.
    style_text: String,
    line: usize,
}

/// The attribute with this local name, if present (first wins).
fn attr<'a>(el: &'a Element, local: &str) -> Option<&'a str> {
    el.attrs
        .iter()
        .find(|(n, _)| local_name(n) == local)
        .map(|(_, v)| v.as_str())
}

/// Build the element tree under the depth and element budgets.
fn build_tree(text: &str, limits: &SvgLimits) -> Result<Element, SvgError> {
    let mut lexer = Lexer::new(text);
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;
    let mut elements = 0usize;
    while let Some(lexeme) = lexer.next_lexeme()? {
        match lexeme {
            Lexeme::Start {
                name,
                attrs,
                self_closing,
                line,
            } => {
                elements += 1;
                if elements > limits.max_elements {
                    return Err(SvgError::TooManyElements {
                        limit: limits.max_elements,
                    });
                }
                let el = Element {
                    name,
                    attrs,
                    children: Vec::new(),
                    style_text: String::new(),
                    line,
                };
                if self_closing {
                    match stack.last_mut() {
                        Some(parent) => parent.children.push(el),
                        None => {
                            if root.replace(el).is_some() {
                                return Err(malformed(line, "multiple root elements"));
                            }
                        }
                    }
                } else {
                    let depth = stack.len() + 1;
                    if depth > limits.max_depth {
                        return Err(SvgError::TooDeep {
                            depth,
                            limit: limits.max_depth,
                        });
                    }
                    stack.push(el);
                }
            }
            Lexeme::End { name, line } => {
                let el = stack.pop().ok_or_else(|| {
                    malformed(line, format!("end tag `</{name}>` has no open element"))
                })?;
                if el.name != name {
                    return Err(malformed(
                        line,
                        format!("end tag `</{name}>` does not match `<{}>`", el.name),
                    ));
                }
                match stack.last_mut() {
                    Some(parent) => parent.children.push(el),
                    None => {
                        if root.replace(el).is_some() {
                            return Err(malformed(line, "multiple root elements"));
                        }
                    }
                }
            }
            Lexeme::Text {
                raw,
                decode_entities,
                line,
            } => {
                if let Some(parent) = stack.last_mut()
                    && local_name(&parent.name) == "style"
                {
                    if decode_entities {
                        parent
                            .style_text
                            .push_str(&Lexer::decode_entities(raw, line)?);
                    } else {
                        parent.style_text.push_str(raw);
                    }
                }
            }
        }
    }
    if let Some(open) = stack.last() {
        return Err(malformed(
            open.line,
            format!("unclosed element `<{}>`", open.name),
        ));
    }
    root.ok_or_else(|| malformed(1, "empty document: no root element"))
}

// ------------------------------------------------------------ value parses

/// A resolved length: user units (unit-less and absolute units already
/// converted to px at 96 dpi) or a fraction of a context reference.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Length {
    User(f64),
    Percent(f64),
}

impl Length {
    fn value(self) -> f64 {
        match self {
            Self::User(value) | Self::Percent(value) => value,
        }
    }
}

/// The viewport percentages resolve against (per SVG §7.10).
#[derive(Debug, Clone, Copy)]
struct Viewport {
    width: f64,
    height: f64,
}

impl Viewport {
    /// Dimensions for percentages in this viewport's own user coordinate system.
    fn user_space(self, view_box: Option<[f64; 4]>) -> Self {
        match view_box {
            Some([_, _, width, height]) => Self { width, height },
            None => self,
        }
    }

    fn x(self, l: Length) -> f64 {
        match l {
            Length::User(n) => n,
            Length::Percent(p) => p * self.width,
        }
    }

    fn y(self, l: Length) -> f64 {
        match l {
            Length::User(n) => n,
            Length::Percent(p) => p * self.height,
        }
    }

    fn other(self, l: Length) -> f64 {
        match l {
            Length::User(n) => n,
            Length::Percent(p) => p * self.diagonal(),
        }
    }

    /// The normalized diagonal: `sqrt(w² + h²) / sqrt(2)`.
    fn diagonal(self) -> f64 {
        ((self.width * self.width + self.height * self.height) / 2.0).sqrt()
    }
}

/// Scan the longest valid SVG-number prefix; returns its end offset.
fn number_prefix_end(text: &str) -> usize {
    let b = text.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let mut digits = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return 0;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let exp_start = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > exp_start {
            i = j;
        }
    }
    i
}

/// Parse a finite f64, refusing `nan`/`inf`/overflow by name.
fn parse_number(text: &str, line: usize, context: &'static str) -> Result<f64, SvgError> {
    let t = text.trim();
    let n: f64 = t
        .parse()
        .map_err(|_| malformed(line, format!("{context} {t:?} is not a number")))?;
    if !n.is_finite() {
        return Err(SvgError::NonFinite { line, context });
    }
    Ok(n)
}

/// Parse a length: number plus optional unit (`px pt pc mm cm in %`).
fn parse_length(text: &str, line: usize, context: &'static str) -> Result<Length, SvgError> {
    let t = text.trim();
    let end = number_prefix_end(t);
    if end == 0 {
        // `nan`/`inf` spell no numeric prefix but parse as f64: refuse
        // them by name rather than as a generic malformation.
        if t.parse::<f64>().is_ok() {
            return Err(SvgError::NonFinite { line, context });
        }
        return Err(malformed(line, format!("{context} {t:?} is not a length")));
    }
    let n = parse_number(&t[..end], line, context)?;
    match t[end..].trim() {
        "" | "px" => Ok(Length::User(n)),
        "pt" => Ok(Length::User(n * (96.0 / 72.0))),
        "pc" => Ok(Length::User(n * 16.0)),
        "mm" => Ok(Length::User(n * (96.0 / 25.4))),
        "cm" => Ok(Length::User(n * (96.0 / 2.54))),
        "in" => Ok(Length::User(n * 96.0)),
        "%" => Ok(Length::Percent(n / 100.0)),
        unit @ ("em" | "ex") => Err(malformed(
            line,
            format!("{context}: font-relative unit `{unit}` is outside the supported subset"),
        )),
        unit => Err(malformed(line, format!("{context}: unknown unit `{unit}`"))),
    }
}

/// Parse a clamped [0, 1] opacity (a bare number or a percentage).
fn parse_opacity(text: &str, line: usize, context: &'static str) -> Result<f64, SvgError> {
    let t = text.trim();
    let v = if let Some(pct) = t.strip_suffix('%') {
        parse_number(pct, line, context)? / 100.0
    } else {
        parse_number(t, line, context)?
    };
    Ok(v.clamp(0.0, 1.0))
}

/// Parse a whitespace/comma-separated list of finite numbers.
fn parse_number_list(text: &str, line: usize, context: &'static str) -> Result<Vec<f64>, SvgError> {
    let mut out = Vec::new();
    for piece in text.split(|c: char| c.is_ascii_whitespace() || c == ',') {
        if piece.is_empty() {
            continue;
        }
        out.push(parse_number(piece, line, context)?);
    }
    Ok(out)
}

// ------------------------------------------------------------------ colors

/// Parse the body of `rgb(...)`/`rgba(...)`: comma- or space-separated,
/// components as 0–255 integers or percentages, optional alpha.
fn parse_rgb_function(inner: &str, line: usize) -> Result<(Srgb, f64), SvgError> {
    let parts: Vec<&str> = if inner.contains(',') {
        inner.split(',').map(str::trim).collect()
    } else {
        inner.split_ascii_whitespace().collect()
    };
    if parts.len() != 3 && parts.len() != 4 {
        return Err(malformed(
            line,
            format!("rgb() takes 3 or 4 components, got {}", parts.len()),
        ));
    }
    let component = |piece: &str| -> Result<f64, SvgError> {
        if let Some(pct) = piece.strip_suffix('%') {
            Ok(parse_number(pct, line, "rgb() component")? / 100.0)
        } else {
            Ok(parse_number(piece, line, "rgb() component")? / 255.0)
        }
    };
    let r = component(parts[0])?.clamp(0.0, 1.0);
    let g = component(parts[1])?.clamp(0.0, 1.0);
    let b = component(parts[2])?.clamp(0.0, 1.0);
    let a = if parts.len() == 4 {
        parse_opacity(parts[3], line, "rgb() alpha")?
    } else {
        1.0
    };
    Ok((Srgb { r, g, b }, a))
}

/// Look up a CSS/SVG color keyword, independent of scene-library palettes.
///
/// Names are ASCII-case-insensitive. The full CSS table is shared by SVG
/// imports and front-door color options. Unknown names, hex strings, functional
/// colors, and paint keywords such as `none` and `currentColor` return `None`.
#[must_use]
pub fn named_color(name: &str) -> Option<Srgb> {
    let hex: u32 = match name.to_ascii_lowercase().as_str() {
        "aliceblue" => 0xf0f8ff,
        "antiquewhite" => 0xfaebd7,
        "aqua" => 0x00ffff,
        "aquamarine" => 0x7fffd4,
        "azure" => 0xf0ffff,
        "beige" => 0xf5f5dc,
        "bisque" => 0xffe4c4,
        "black" => 0x000000,
        "blanchedalmond" => 0xffebcd,
        "blue" => 0x0000ff,
        "blueviolet" => 0x8a2be2,
        "brown" => 0xa52a2a,
        "burlywood" => 0xdeb887,
        "cadetblue" => 0x5f9ea0,
        "chartreuse" => 0x7fff00,
        "chocolate" => 0xd2691e,
        "coral" => 0xff7f50,
        "cornflowerblue" => 0x6495ed,
        "cornsilk" => 0xfff8dc,
        "crimson" => 0xdc143c,
        "cyan" => 0x00ffff,
        "darkblue" => 0x00008b,
        "darkcyan" => 0x008b8b,
        "darkgoldenrod" => 0xb8860b,
        "darkgray" | "darkgrey" => 0xa9a9a9,
        "darkgreen" => 0x006400,
        "darkkhaki" => 0xbdb76b,
        "darkmagenta" => 0x8b008b,
        "darkolivegreen" => 0x556b2f,
        "darkorange" => 0xff8c00,
        "darkorchid" => 0x9932cc,
        "darkred" => 0x8b0000,
        "darksalmon" => 0xe9967a,
        "darkseagreen" => 0x8fbc8f,
        "darkslateblue" => 0x483d8b,
        "darkslategray" | "darkslategrey" => 0x2f4f4f,
        "darkturquoise" => 0x00ced1,
        "darkviolet" => 0x9400d3,
        "deeppink" => 0xff1493,
        "deepskyblue" => 0x00bfff,
        "dimgray" | "dimgrey" => 0x696969,
        "dodgerblue" => 0x1e90ff,
        "firebrick" => 0xb22222,
        "floralwhite" => 0xfffaf0,
        "forestgreen" => 0x228b22,
        "fuchsia" => 0xff00ff,
        "gainsboro" => 0xdcdcdc,
        "ghostwhite" => 0xf8f8ff,
        "gold" => 0xffd700,
        "goldenrod" => 0xdaa520,
        "gray" | "grey" => 0x808080,
        "green" => 0x008000,
        "greenyellow" => 0xadff2f,
        "honeydew" => 0xf0fff0,
        "hotpink" => 0xff69b4,
        "indianred" => 0xcd5c5c,
        "indigo" => 0x4b0082,
        "ivory" => 0xfffff0,
        "khaki" => 0xf0e68c,
        "lavender" => 0xe6e6fa,
        "lavenderblush" => 0xfff0f5,
        "lawngreen" => 0x7cfc00,
        "lemonchiffon" => 0xfffacd,
        "lightblue" => 0xadd8e6,
        "lightcoral" => 0xf08080,
        "lightcyan" => 0xe0ffff,
        "lightgoldenrodyellow" => 0xfafad2,
        "lightgray" | "lightgrey" => 0xd3d3d3,
        "lightgreen" => 0x90ee90,
        "lightpink" => 0xffb6c1,
        "lightsalmon" => 0xffa07a,
        "lightseagreen" => 0x20b2aa,
        "lightskyblue" => 0x87cefa,
        "lightslategray" | "lightslategrey" => 0x778899,
        "lightsteelblue" => 0xb0c4de,
        "lightyellow" => 0xffffe0,
        "lime" => 0x00ff00,
        "limegreen" => 0x32cd32,
        "linen" => 0xfaf0e6,
        "magenta" => 0xff00ff,
        "maroon" => 0x800000,
        "mediumaquamarine" => 0x66cdaa,
        "mediumblue" => 0x0000cd,
        "mediumorchid" => 0xba55d3,
        "mediumpurple" => 0x9370db,
        "mediumseagreen" => 0x3cb371,
        "mediumslateblue" => 0x7b68ee,
        "mediumspringgreen" => 0x00fa9a,
        "mediumturquoise" => 0x48d1cc,
        "mediumvioletred" => 0xc71585,
        "midnightblue" => 0x191970,
        "mintcream" => 0xf5fffa,
        "mistyrose" => 0xffe4e1,
        "moccasin" => 0xffe4b5,
        "navajowhite" => 0xffdead,
        "navy" => 0x000080,
        "oldlace" => 0xfdf5e6,
        "olive" => 0x808000,
        "olivedrab" => 0x6b8e23,
        "orange" => 0xffa500,
        "orangered" => 0xff4500,
        "orchid" => 0xda70d6,
        "palegoldenrod" => 0xeee8aa,
        "palegreen" => 0x98fb98,
        "paleturquoise" => 0xafeeee,
        "palevioletred" => 0xdb7093,
        "papayawhip" => 0xffefd5,
        "peachpuff" => 0xffdab9,
        "peru" => 0xcd853f,
        "pink" => 0xffc0cb,
        "plum" => 0xdda0dd,
        "powderblue" => 0xb0e0e6,
        "purple" => 0x800080,
        "rebeccapurple" => 0x663399,
        "red" => 0xff0000,
        "rosybrown" => 0xbc8f8f,
        "royalblue" => 0x4169e1,
        "saddlebrown" => 0x8b4513,
        "salmon" => 0xfa8072,
        "sandybrown" => 0xf4a460,
        "seagreen" => 0x2e8b57,
        "seashell" => 0xfff5ee,
        "sienna" => 0xa0522d,
        "silver" => 0xc0c0c0,
        "skyblue" => 0x87ceeb,
        "slateblue" => 0x6a5acd,
        "slategray" | "slategrey" => 0x708090,
        "snow" => 0xfffafa,
        "springgreen" => 0x00ff7f,
        "steelblue" => 0x4682b4,
        "tan" => 0xd2b48c,
        "teal" => 0x008080,
        "thistle" => 0xd8bfd8,
        "tomato" => 0xff6347,
        "turquoise" => 0x40e0d0,
        "violet" => 0xee82ee,
        "wheat" => 0xf5deb3,
        "white" => 0xffffff,
        "whitesmoke" => 0xf5f5f5,
        "yellow" => 0xffff00,
        "yellowgreen" => 0x9acd32,
        _ => return None,
    };
    Some(Srgb::from_rgb8(
        (hex >> 16) as u8,
        (hex >> 8) as u8,
        hex as u8,
    ))
}

/// Parse a color value (not a paint: no `none`/`url()`): hex, `rgb[a()]`,
/// named colors, `currentColor`. Returns the color and an alpha multiplier.
fn parse_color(text: &str, line: usize) -> Result<Option<(Srgb, f64)>, SvgError> {
    let t = text.trim();
    if t.eq_ignore_ascii_case("inherit") {
        return Ok(None);
    }
    if let Some(hex) = t.strip_prefix('#') {
        let color = Srgb::from_hex(t)
            .map_err(|_| malformed(line, format!("malformed hex color {hex:?}")))?;
        return Ok(Some((color, 1.0)));
    }
    let lower = t.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("rgb")
        .map(str::trim_start)
        .map(|r| r.strip_prefix('a').map_or(r, str::trim_start));
    if let Some(body) = rest
        .and_then(|r| r.strip_prefix('('))
        .and_then(|r| r.strip_suffix(')'))
    {
        let (color, alpha) = parse_rgb_function(body, line)?;
        return Ok(Some((color, alpha)));
    }
    if let Some(color) = named_color(t) {
        return Ok(Some((color, 1.0)));
    }
    Err(malformed(line, format!("unknown color {t:?}")))
}

// ------------------------------------------------------------------- style

/// A parsed `fill`/`stroke` value, before id resolution.
#[derive(Debug, Clone, PartialEq)]
enum PaintInput {
    /// SVG `none`.
    None,
    /// A flat color with an alpha multiplier (from `rgba()`/`transparent`).
    Color(Srgb, f64),
    /// `url(#id)` — resolved against the id map at emission time so a
    /// gradient or pattern is rejected by name, never silently dropped.
    Url(String),
    /// `currentColor` — resolved from the cascaded `color` at emission.
    CurrentColor,
    /// The corresponding paint of the shape that instantiated this marker.
    ContextFill,
    ContextStroke,
}

/// The cascading style state. Fields not set on an element inherit from its
/// parent (SVG/CSS inheritance for the accepted subset).
#[derive(Debug, Clone)]
struct Style {
    fill: PaintInput,
    fill_opacity: f64,
    fill_rule: FillRule,
    clip_rule: FillRule,
    clip_path: Option<String>,
    stroke: PaintInput,
    stroke_width: Length,
    stroke_opacity: f64,
    line_cap: LineCap,
    line_join: LineJoin,
    miter_limit: f64,
    dash: Vec<Length>,
    dash_offset: Length,
    /// This element's opacity, before the documented group-opacity fold.
    local_opacity: f64,
    opacity: f64,
    color: Srgb,
    color_alpha: f64,
    display_none: bool,
    visibility_hidden: bool,
    markers: [Option<String>; 3],
    overflow_hidden: bool,
}

const BLACK: Srgb = Srgb {
    r: 0.0,
    g: 0.0,
    b: 0.0,
};

impl Default for Style {
    /// The SVG initial values.
    fn default() -> Self {
        Self {
            fill: PaintInput::Color(BLACK, 1.0),
            fill_opacity: 1.0,
            fill_rule: FillRule::NonZero,
            clip_rule: FillRule::NonZero,
            clip_path: None,
            stroke: PaintInput::None,
            stroke_width: Length::User(1.0),
            stroke_opacity: 1.0,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            miter_limit: 4.0,
            dash: Vec::new(),
            dash_offset: Length::User(0.0),
            local_opacity: 1.0,
            opacity: 1.0,
            color: BLACK,
            color_alpha: 1.0,
            display_none: false,
            visibility_hidden: false,
            markers: [None, None, None],
            overflow_hidden: false,
        }
    }
}

/// Maximum number of distinct inherited paint default properties.
pub const MAX_SVG_STYLE_DEFAULT_PROPERTIES: usize = 5;

/// Maximum combined UTF-8 byte length of default property names and values.
/// This is independent of the document byte budget; defaults never rewrite or
/// enlarge the source document.
pub const MAX_SVG_STYLE_DEFAULT_BYTES: usize = 4096;

/// Validated paint defaults inherited by the SVG root before its own cascade.
///
/// The supported properties are `fill`, `fill-opacity`, `stroke`,
/// `stroke-opacity`, and `stroke-width`, matching the Reference
/// `SVGMobject.generate_config_style_dict` surface. They use the same typed
/// paint, alpha and length parsing as document attributes, including `none`,
/// `currentColor`, `rgba()`, percentages, and absolute length units.
///
/// Default opacities are inherited channel values, not an ancestor `opacity`
/// multiplier. An authored channel opacity replaces its default; authored
/// group opacity still multiplies both channels. `Default` preserves the SVG
/// initial values exactly.
#[derive(Debug, Clone, Default)]
pub struct SvgStyleDefaults {
    style: Style,
}

impl SvgStyleDefaults {
    /// Validate and parse inherited properties without parsing a document or
    /// allocating geometry. Each property may appear at most once.
    ///
    /// `inherit`, `initial`, and `unset` all select the ordinary SVG initial
    /// value here because these defaults have no styled parent. Fragment paint
    /// references are resolved against the eventual document; external paint
    /// references are refused immediately.
    ///
    /// # Errors
    /// Unknown/repeated properties or input beyond the independent five-entry,
    /// 4096-byte budget; malformed, unsupported, or nonfinite SVG values.
    pub fn from_properties<'a>(
        properties: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self, SvgError> {
        const NAMES: [&str; MAX_SVG_STYLE_DEFAULT_PROPERTIES] = [
            "fill",
            "fill-opacity",
            "stroke",
            "stroke-opacity",
            "stroke-width",
        ];
        let mut values = [None; MAX_SVG_STYLE_DEFAULT_PROPERTIES];
        let mut bytes = 0usize;
        for (count, (name, value)) in properties.into_iter().enumerate() {
            if count >= MAX_SVG_STYLE_DEFAULT_PROPERTIES {
                return Err(SvgError::InvalidStyleDefaults {
                    message: format!("property count exceeds {MAX_SVG_STYLE_DEFAULT_PROPERTIES}"),
                });
            }
            bytes = bytes.saturating_add(name.len()).saturating_add(value.len());
            if bytes > MAX_SVG_STYLE_DEFAULT_BYTES {
                return Err(SvgError::InvalidStyleDefaults {
                    message: format!("input exceeds {MAX_SVG_STYLE_DEFAULT_BYTES} bytes"),
                });
            }
            let Some(index) = NAMES.iter().position(|known| *known == name) else {
                return Err(SvgError::InvalidStyleDefaults {
                    message: format!("unsupported property {name:?}"),
                });
            };
            if values[index].replace(value).is_some() {
                return Err(SvgError::InvalidStyleDefaults {
                    message: format!("repeated property {name:?}"),
                });
            }
        }
        let mut style = Style::default();
        for (name, value) in NAMES.into_iter().zip(values) {
            let Some(value) = value else { continue };
            let value = value.trim();
            if ["inherit", "initial", "unset"]
                .iter()
                .any(|keyword| value.eq_ignore_ascii_case(keyword))
            {
                continue;
            }
            if value.eq_ignore_ascii_case("revert") || value.eq_ignore_ascii_case("revert-layer") {
                return Err(unsupported(1, "CSS revert"));
            }
            style.apply(name, value, 1)?;
        }
        // A finite length with a physical unit can overflow during conversion
        // to user units. Reject it even when the document would hide its paint.
        if !style.stroke_width.value().is_finite() {
            return Err(SvgError::NonFinite {
                line: 1,
                context: "default stroke-width",
            });
        }
        Ok(Self { style })
    }
}

/// The cascaded presentation properties (accepted subset, module docs).
const PRESENTATION_PROPERTIES: &[&str] = &[
    "fill",
    "fill-opacity",
    "fill-rule",
    "clip-rule",
    "clip-path",
    "stroke",
    "stroke-width",
    "stroke-opacity",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-dasharray",
    "stroke-dashoffset",
    "opacity",
    "color",
    "display",
    "visibility",
    "marker",
    "marker-start",
    "marker-mid",
    "marker-end",
    "overflow",
];

// ------------------------------------------------------------- embedded CSS

/// CSS is resolved before geometry or native record allocation.
#[derive(Debug, Default)]
struct StyleSheet {
    rules: Vec<CssRule>,
    selector_count: usize,
}

#[derive(Debug)]
struct CssRule {
    selectors: Vec<CssSelector>,
    declarations: Vec<CssDeclaration>,
}

#[derive(Debug)]
struct CssSelector {
    steps: Vec<CssCompound>,
    specificity: [usize; 4],
}

#[derive(Debug)]
struct CssCompound {
    /// True when joined to the preceding compound by a direct-child combinator.
    direct_child: bool,
    tag: Option<String>,
    ids: Vec<String>,
    classes: Vec<String>,
    bytes: usize,
}

#[derive(Debug)]
struct CssDeclaration {
    property: usize,
    value: String,
    important: bool,
    line: usize,
}

/// Importance precedes specificity. Inline declarations have the leading
/// specificity component; a universal rule ties a presentation attribute and
/// wins because rules are visited later. Equal priorities always keep the last
/// declaration, including repeats within one declaration block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CssPriority {
    important: bool,
    specificity: [usize; 4],
}

#[derive(Clone, Copy)]
struct CssWinner<'a> {
    value: &'a str,
    line: usize,
    priority: CssPriority,
}

fn offer_css<'a>(winners: &mut [Option<CssWinner<'a>>], property: usize, candidate: CssWinner<'a>) {
    // Expand the shorthand when offering declarations, not after the cascade:
    // source order and !important must compete independently for each longhand.
    if PRESENTATION_PROPERTIES[property] == "marker" {
        for (index, name) in PRESENTATION_PROPERTIES.iter().enumerate() {
            if matches!(*name, "marker-start" | "marker-mid" | "marker-end") {
                offer_css(winners, index, candidate);
            }
        }
        return;
    }
    if winners[property].is_none_or(|current| candidate.priority >= current.priority) {
        winners[property] = Some(candidate);
    }
}

struct CssWork {
    remaining: usize,
    limit: usize,
}

impl CssWork {
    fn new(limit: usize) -> Self {
        Self {
            remaining: limit,
            limit,
        }
    }

    fn charge(&mut self, amount: usize) -> Result<(), SvgError> {
        self.remaining = self
            .remaining
            .checked_sub(amount)
            .ok_or(SvgError::TooMuchCssWork { limit: self.limit })?;
        Ok(())
    }
}

/// Mask comments without concatenating distinct CSS tokens. Byte offsets stay
/// unchanged so selectors can read the original token boundaries: `rect/**/.a`
/// is a compound, but `re/**/ct` must not turn into the type selector `rect`.
fn css_without_comments(text: &str, line: usize) -> Result<String, SvgError> {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut i = 0;
    let mut quote = None;
    while i < bytes.len() {
        match (quote, bytes[i]) {
            (_, b'\\') => return Err(unsupported(line, "CSS escapes")),
            (Some(open), close) if open == close => quote = None,
            (None, b'\'' | b'"') => quote = Some(bytes[i]),
            (None, b'/') if bytes.get(i + 1) == Some(&b'*') => {
                out.push_str(&text[copied..i]);
                let end = text[i + 2..]
                    .find("*/")
                    .ok_or_else(|| malformed(line, "unterminated CSS comment"))?;
                let consumed = end + 4;
                out.extend(std::iter::repeat_n(' ', consumed));
                i += consumed;
                copied = i;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out.push_str(&text[copied..]);
    Ok(out)
}

/// Find a separator outside quoted strings and function arguments. Returned
/// offsets always name ASCII bytes and therefore UTF-8 character boundaries.
fn css_separator(text: &str, separators: &[u8], line: usize) -> Result<Option<usize>, SvgError> {
    let mut quote = None;
    let mut depth = 0usize;
    for (i, byte) in text.bytes().enumerate() {
        match (quote, byte) {
            (_, b'\\') => return Err(unsupported(line, "CSS escapes")),
            (Some(open), close) if open == close => quote = None,
            (Some(_), _) => {}
            (None, b'\'' | b'"') => quote = Some(byte),
            (None, b'(') => depth += 1,
            (None, b')') => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| malformed(line, "unmatched CSS `)`"))?;
            }
            (None, _) if depth == 0 && separators.contains(&byte) => return Ok(Some(i)),
            _ => {}
        }
    }
    if quote.is_some() || depth != 0 {
        return Err(malformed(line, "unterminated CSS string or function"));
    }
    Ok(None)
}

fn css_identifier_end(text: &str, line: usize) -> Result<usize, SvgError> {
    let bytes = text.as_bytes();
    let start = |byte: u8| byte.is_ascii_alphabetic() || byte == b'_';
    let admitted = bytes.first().is_some_and(|&byte| start(byte))
        || (bytes.first() == Some(&b'-')
            && bytes
                .get(1)
                .is_some_and(|&byte| start(byte) || byte == b'-'));
    if !admitted {
        return Err(unsupported(line, "CSS selector"));
    }
    Ok(bytes
        .iter()
        .take_while(|&&byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        .count())
}

fn css_whitespace(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\u{000c}')
}

fn css_trim(text: &str) -> &str {
    text.trim_matches(css_whitespace)
}

fn css_trim_start(text: &str) -> &str {
    text.trim_start_matches(css_whitespace)
}

fn css_skip_comments(mut text: &str, line: usize) -> Result<&str, SvgError> {
    while let Some(tail) = text.strip_prefix("/*") {
        let end = tail
            .find("*/")
            .ok_or_else(|| malformed(line, "unterminated CSS comment"))?;
        text = &tail[end + 2..];
    }
    Ok(text)
}

fn css_skip_trivia(mut text: &str, line: usize) -> Result<&str, SvgError> {
    loop {
        let tail = css_skip_comments(css_trim_start(text), line)?;
        if tail.len() == text.len() {
            return Ok(tail);
        }
        text = tail;
    }
}

#[derive(Clone, Copy)]
struct CssSubject<'a> {
    tag: &'a str,
    id: Option<&'a str>,
    classes: &'a str,
}

impl CssSelector {
    fn parse(text: &str, line: usize, count: &mut usize, limit: usize) -> Result<Self, SvgError> {
        let mut rest = css_skip_trivia(css_trim(text), line)?;
        if rest.is_empty() {
            return Err(malformed(line, "empty CSS selector"));
        }
        let mut steps = Vec::new();
        let mut specificity = [0; 4];
        let mut direct_child = false;
        loop {
            if *count >= limit {
                return Err(SvgError::TooManyCssRules { limit });
            }
            *count += 1;
            let start_len = rest.len();
            let mut compound = CssCompound {
                direct_child,
                tag: None,
                ids: Vec::new(),
                classes: Vec::new(),
                bytes: 0,
            };
            if let Some(tail) = rest.strip_prefix('*') {
                rest = tail;
            } else if !rest.starts_with(['.', '#']) {
                let end = css_identifier_end(rest, line)?;
                compound.tag = Some(rest[..end].to_owned());
                specificity[3] += 1;
                rest = &rest[end..];
            }
            loop {
                rest = css_skip_comments(rest, line)?;
                let (is_id, tail) = match rest.as_bytes().first() {
                    Some(b'#') => (true, &rest[1..]),
                    Some(b'.') => (false, &rest[1..]),
                    _ => break,
                };
                let tail = css_skip_comments(tail, line)?;
                let end = css_identifier_end(tail, line)?;
                if is_id {
                    compound.ids.push(tail[..end].to_owned());
                    specificity[1] += 1;
                } else {
                    compound.classes.push(tail[..end].to_owned());
                    specificity[2] += 1;
                }
                rest = &tail[end..];
            }
            compound.bytes = start_len - rest.len();
            steps.push(compound);
            let tail = css_skip_trivia(rest, line)?;
            if tail.is_empty() {
                break;
            }
            if let Some(after) = tail.strip_prefix('>') {
                direct_child = true;
                rest = css_skip_trivia(after, line)?;
            } else if tail.len() < rest.len() {
                direct_child = false;
                rest = tail;
            } else {
                return Err(unsupported(line, "CSS selector"));
            }
        }
        Ok(Self { steps, specificity })
    }

    fn matches(&self, path: &[CssSubject<'_>], work: &mut CssWork) -> Result<bool, SvgError> {
        // Match runs of direct children as units, working up the ancestor path.
        // For a descendant combinator the nearest *complete* matching run leaves
        // every possible ancestor available to the remaining selector. This
        // avoids recursive backtracking when nested groups share a class.
        let mut steps = self.steps.as_slice();
        let mut candidates = path;
        let mut anchored = true;
        work.charge(steps.len())?;
        while !steps.is_empty() {
            let start = steps
                .iter()
                .rposition(|step| !step.direct_child)
                .unwrap_or(0);
            let (remaining, run) = steps.split_at(start);
            loop {
                let Some(end) = candidates.len().checked_sub(run.len()) else {
                    return Ok(false);
                };
                let mut matched = true;
                for (step, subject) in run.iter().zip(&candidates[end..]).rev() {
                    if !step.matches(*subject, work)? {
                        matched = false;
                        break;
                    }
                }
                if matched {
                    candidates = &candidates[..end];
                    break;
                }
                if anchored {
                    return Ok(false);
                }
                candidates = &candidates[..candidates.len() - 1];
            }
            steps = remaining;
            anchored = false;
        }
        Ok(true)
    }
}

impl CssCompound {
    fn matches(&self, subject: CssSubject<'_>, work: &mut CssWork) -> Result<bool, SvgError> {
        let CssSubject { tag, id, classes } = subject;
        // Each term may inspect the complete class/id string. Charge that
        // conservative bound before matching, not after attacker-sized scans.
        let text_bytes = tag
            .len()
            .saturating_add(id.map_or(0, str::len))
            .saturating_add(classes.len())
            .saturating_add(1);
        let terms = self
            .ids
            .len()
            .saturating_add(self.classes.len())
            .saturating_add(1);
        work.charge(text_bytes.saturating_mul(terms).saturating_add(self.bytes))?;
        Ok(self.tag.as_deref().is_none_or(|expected| expected == tag)
            && self
                .ids
                .iter()
                .all(|expected| id == Some(expected.as_str()))
            && self.classes.iter().all(|expected| {
                classes
                    .split_ascii_whitespace()
                    .any(|class| class == expected)
            }))
    }
}

fn css_declarations(
    text: &str,
    line: usize,
    strict: bool,
) -> Result<Vec<CssDeclaration>, SvgError> {
    let mut declarations = Vec::new();
    let mut rest = text;
    while !css_trim(rest).is_empty() {
        let end = css_separator(rest, b";{}", line)?.unwrap_or(rest.len());
        if rest.as_bytes().get(end).is_some_and(|byte| *byte != b';') {
            return Err(unsupported(line, "CSS nesting"));
        }
        let declaration = css_trim(&rest[..end]);
        rest = rest.get(end + 1..).unwrap_or("");
        if declaration.is_empty() {
            continue;
        }
        let (name, value) = declaration
            .split_once(':')
            .ok_or_else(|| malformed(line, "CSS declaration has no `:`"))?;
        let name = css_trim(name).to_ascii_lowercase();
        let mut value = css_trim(value);
        let important = if let Some(bang) = css_separator(value, b"!", line)? {
            if !css_trim(&value[bang + 1..]).eq_ignore_ascii_case("important") {
                return Err(malformed(line, "invalid CSS priority"));
            }
            value = css_trim(&value[..bang]);
            true
        } else {
            false
        };
        if value.is_empty() {
            return Err(malformed(line, "CSS declaration has an empty value"));
        }
        let Some(property) = PRESENTATION_PROPERTIES
            .iter()
            .position(|&known| known == name)
        else {
            let refused = match name.as_str() {
                "mask" | "filter" => Some(name.as_str()),
                _ => None,
            };
            if let Some(feature) = refused {
                if !value.eq_ignore_ascii_case("none") {
                    return Err(unsupported(line, feature));
                }
            } else if strict {
                return Err(unsupported(line, &format!("CSS property `{name}`")));
            }
            continue;
        };
        // All admitted paint/number/keyword values use ASCII. Do not let the
        // older SVG value parsers' Unicode trim turn a CSS identifier containing
        // a nonbreaking space into a different, accepted color or keyword.
        if !value.is_ascii() {
            return Err(unsupported(line, "CSS value"));
        }
        declarations.push(CssDeclaration {
            property,
            value: value.to_owned(),
            important,
            line,
        });
    }
    Ok(declarations)
}

impl StyleSheet {
    fn collect(&mut self, el: &Element, limits: &SvgLimits) -> Result<(), SvgError> {
        if local_name(&el.name) == "style" {
            if !el.children.is_empty() {
                return Err(malformed(
                    el.line,
                    "style elements contain only CSS character data",
                ));
            }
            if attr(el, "href").is_some() {
                return Err(unsupported(el.line, "external stylesheet"));
            }
            if attr(el, "type").is_some_and(|value| {
                !css_trim(value).is_empty() && !css_trim(value).eq_ignore_ascii_case("text/css")
            }) {
                return Err(unsupported(el.line, "stylesheet type"));
            }
            if attr(el, "media").is_some_and(|value| {
                !css_trim(value).is_empty() && !css_trim(value).eq_ignore_ascii_case("all")
            }) {
                return Err(unsupported(el.line, "CSS media query"));
            }
            if attr(el, "title").is_some_and(|value| !value.is_empty()) {
                return Err(unsupported(el.line, "alternate stylesheet"));
            }
            if attr(el, "scoped").is_some() {
                return Err(unsupported(el.line, "scoped stylesheet"));
            }
            let source = css_without_comments(&el.style_text, el.line)?;
            let mut rest = css_trim_start(&source);
            while !rest.is_empty() {
                if rest.starts_with('@') {
                    return Err(unsupported(el.line, "CSS at-rule"));
                }
                let open = css_separator(rest, b"{}", el.line)?
                    .ok_or_else(|| malformed(el.line, "CSS rule has no declaration block"))?;
                if rest.as_bytes()[open] != b'{' {
                    return Err(malformed(el.line, "unexpected CSS `}`"));
                }
                let mut selectors = Vec::new();
                let mut selector_offset = source.len() - rest.len();
                for text in rest[..open].split(',') {
                    selectors.push(CssSelector::parse(
                        &el.style_text[selector_offset..selector_offset + text.len()],
                        el.line,
                        &mut self.selector_count,
                        limits.max_css_rules,
                    )?);
                    selector_offset += text.len() + 1;
                }
                let body = &rest[open + 1..];
                let close = css_separator(body, b"{}", el.line)?
                    .ok_or_else(|| malformed(el.line, "unterminated CSS declaration block"))?;
                if body.as_bytes()[close] != b'}' {
                    return Err(unsupported(el.line, "CSS nesting"));
                }
                let declarations = css_declarations(&body[..close], el.line, true)?;
                self.rules.push(CssRule {
                    selectors,
                    declarations,
                });
                rest = css_trim_start(&body[close + 1..]);
            }
        }
        for child in &el.children {
            self.collect(child, limits)?;
        }
        Ok(())
    }
}

impl Style {
    /// Inherited owned values spend the same budget as authored declarations:
    /// short use/marker fan-outs must not duplicate large dash or URL payloads.
    fn payload_work(&self) -> usize {
        let paint_bytes = |paint: &PaintInput| match paint {
            PaintInput::Url(id) => id.len(),
            _ => 0,
        };
        self.markers.iter().flatten().fold(
            self.dash
                .len()
                .saturating_mul(std::mem::size_of::<Length>())
                .saturating_add(paint_bytes(&self.fill))
                .saturating_add(paint_bytes(&self.stroke))
                .saturating_add(self.clip_path.as_ref().map_or(0, String::len)),
            |work, id| work.saturating_add(id.len()),
        )
    }

    /// Resolve each property once, then apply its winning value to the inherited
    /// computed style. Applying every candidate in sequence would incorrectly
    /// multiply overridden opacities and make `display:none` irreversible.
    fn cascade(
        &mut self,
        el: &Element,
        sheet: &StyleSheet,
        path: &[CssSubject<'_>],
        work: &mut CssWork,
    ) -> Result<(), SvgError> {
        let inline = if let Some(text) = attr(el, "style") {
            work.charge(text.len().saturating_add(1))?;
            css_declarations(&css_without_comments(text, el.line)?, el.line, false)?
        } else {
            Vec::new()
        };
        let mut winners = [None; PRESENTATION_PROPERTIES.len()];
        for (raw_name, value) in &el.attrs {
            let name = local_name(raw_name);
            if let Some(property) = PRESENTATION_PROPERTIES
                .iter()
                .position(|&known| known == name)
            {
                offer_css(
                    &mut winners,
                    property,
                    CssWinner {
                        value,
                        line: el.line,
                        priority: CssPriority {
                            important: false,
                            specificity: [0; 4],
                        },
                    },
                );
            }
        }
        if !sheet.rules.is_empty() {
            for rule in &sheet.rules {
                let mut specificity = None;
                for selector in &rule.selectors {
                    if selector.matches(path, work)? {
                        specificity = specificity.max(Some(selector.specificity));
                    }
                }
                if let Some(specificity) = specificity {
                    for declaration in &rule.declarations {
                        work.charge(declaration.value.len().saturating_add(1))?;
                        offer_css(
                            &mut winners,
                            declaration.property,
                            CssWinner {
                                value: &declaration.value,
                                line: declaration.line,
                                priority: CssPriority {
                                    important: declaration.important,
                                    specificity,
                                },
                            },
                        );
                    }
                }
            }
        }
        for declaration in &inline {
            offer_css(
                &mut winners,
                declaration.property,
                CssWinner {
                    value: &declaration.value,
                    line: declaration.line,
                    priority: CssPriority {
                        important: declaration.important,
                        specificity: [1, 0, 0, 0],
                    },
                },
            );
        }
        let parent_opacity = self.opacity;
        let parent_local_opacity = self.local_opacity;
        let parent_display_none = self.display_none;
        let parent_overflow_hidden = self.overflow_hidden;
        let parent_clip_path = self.clip_path.take();
        // Opacity and display do not inherit. Ancestor display:none is handled
        // by subtree elision; ancestor opacity is folded after local resolution.
        self.local_opacity = 1.0;
        self.display_none = false;
        // SVG's user-agent default clips marker viewports. Other elements keep
        // the existing document processor's explicit viewport-overflow policy.
        self.overflow_hidden = local_name(&el.name) == "marker";
        for (name, winner) in PRESENTATION_PROPERTIES.iter().zip(winners) {
            let Some(winner) = winner else { continue };
            let value = winner.value.trim();
            let inherited = !matches!(*name, "opacity" | "display" | "overflow" | "clip-path");
            if value.eq_ignore_ascii_case("inherit") {
                if *name == "opacity" {
                    self.local_opacity = parent_local_opacity;
                } else if *name == "display" {
                    self.display_none = parent_display_none;
                } else if *name == "overflow" {
                    self.overflow_hidden = parent_overflow_hidden;
                } else if *name == "clip-path" {
                    work.charge(parent_clip_path.as_ref().map_or(0, String::len))?;
                    self.clip_path = parent_clip_path.clone();
                }
            } else if value.eq_ignore_ascii_case("initial")
                || (value.eq_ignore_ascii_case("unset") && !inherited)
            {
                self.initial_property(name);
            } else if value.eq_ignore_ascii_case("unset") {
                // Every inherited property still has its parent's computed value.
            } else if value.eq_ignore_ascii_case("revert")
                || value.eq_ignore_ascii_case("revert-layer")
            {
                return Err(unsupported(winner.line, "CSS revert"));
            } else {
                self.apply(name, value, winner.line)?;
            }
        }
        self.opacity = parent_opacity * self.local_opacity;
        Ok(())
    }

    fn initial_property(&mut self, name: &str) {
        let initial = Self::default();
        match name {
            "fill" => self.fill = initial.fill,
            "fill-opacity" => self.fill_opacity = initial.fill_opacity,
            "fill-rule" => self.fill_rule = initial.fill_rule,
            "clip-rule" => self.clip_rule = initial.clip_rule,
            "clip-path" => self.clip_path = None,
            "stroke" => self.stroke = initial.stroke,
            "stroke-width" => self.stroke_width = initial.stroke_width,
            "stroke-opacity" => self.stroke_opacity = initial.stroke_opacity,
            "stroke-linecap" => self.line_cap = initial.line_cap,
            "stroke-linejoin" => self.line_join = initial.line_join,
            "stroke-miterlimit" => self.miter_limit = initial.miter_limit,
            "stroke-dasharray" => self.dash.clear(),
            "stroke-dashoffset" => self.dash_offset = initial.dash_offset,
            "opacity" => self.local_opacity = initial.local_opacity,
            "color" => {
                self.color = initial.color;
                self.color_alpha = initial.color_alpha;
            }
            "display" => self.display_none = initial.display_none,
            "visibility" => self.visibility_hidden = initial.visibility_hidden,
            "marker-start" => self.markers[0] = None,
            "marker-mid" => self.markers[1] = None,
            "marker-end" => self.markers[2] = None,
            "overflow" => self.overflow_hidden = false,
            _ => {}
        }
    }

    /// Apply one property/value pair.
    fn apply(&mut self, name: &str, value: &str, line: usize) -> Result<(), SvgError> {
        let keyword = value.trim().to_ascii_lowercase();
        match name {
            "fill" => {
                if let Some((paint, _)) = parse_paint(value, line)? {
                    self.fill = paint;
                }
            }
            "stroke" => {
                if let Some((paint, _)) = parse_paint(value, line)? {
                    self.stroke = paint;
                }
            }
            "fill-opacity" => self.fill_opacity = parse_opacity(value, line, "fill-opacity")?,
            "stroke-opacity" => {
                self.stroke_opacity = parse_opacity(value, line, "stroke-opacity")?;
            }
            "opacity" => self.local_opacity = parse_opacity(value, line, "opacity")?,
            "fill-rule" => {
                self.fill_rule = match keyword.as_str() {
                    "nonzero" => FillRule::NonZero,
                    "evenodd" => FillRule::EvenOdd,
                    "inherit" => self.fill_rule,
                    other => {
                        return Err(malformed(line, format!("unknown fill-rule {other:?}")));
                    }
                };
            }
            "clip-rule" => {
                self.clip_rule = match keyword.as_str() {
                    "nonzero" => FillRule::NonZero,
                    "evenodd" => FillRule::EvenOdd,
                    other => return Err(malformed(line, format!("unknown clip-rule {other:?}"))),
                };
            }
            "clip-path" => self.clip_path = fragment_reference(value, line, "clip-path")?,
            "stroke-width" => {
                let w = parse_length(value, line, "stroke-width")?;
                if w.value() < 0.0 {
                    return Err(malformed(line, "stroke-width must be non-negative"));
                }
                self.stroke_width = w;
            }
            "stroke-linecap" => {
                self.line_cap = match keyword.as_str() {
                    "butt" => LineCap::Butt,
                    "round" => LineCap::Round,
                    "square" => LineCap::Square,
                    "inherit" => self.line_cap,
                    other => {
                        return Err(malformed(line, format!("unknown stroke-linecap {other:?}")));
                    }
                };
            }
            "stroke-linejoin" => {
                self.line_join = match keyword.as_str() {
                    "miter" | "miter-clip" => LineJoin::Miter,
                    "round" => LineJoin::Round,
                    "bevel" => LineJoin::Bevel,
                    "inherit" => self.line_join,
                    other => {
                        return Err(malformed(
                            line,
                            format!("unknown stroke-linejoin {other:?}"),
                        ));
                    }
                };
            }
            "stroke-miterlimit" => {
                let m = parse_number(value, line, "stroke-miterlimit")?;
                if m < 1.0 {
                    return Err(malformed(line, "stroke-miterlimit must be at least 1"));
                }
                self.miter_limit = m;
            }
            "stroke-dasharray" => {
                let v = keyword.as_str();
                if v == "none" || v == "inherit" {
                    if v == "none" {
                        self.dash.clear();
                    }
                } else {
                    let mut dash = Vec::new();
                    for piece in v.split(|c: char| c.is_ascii_whitespace() || c == ',') {
                        if piece.is_empty() {
                            continue;
                        }
                        let d = parse_length(piece, line, "stroke-dasharray")?;
                        if d.value() < 0.0 {
                            return Err(malformed(
                                line,
                                "stroke-dasharray values must be non-negative",
                            ));
                        }
                        dash.push(d);
                    }
                    // Per spec, an all-zero dasharray renders solid.
                    if dash.iter().any(|d| d.value() > 0.0) {
                        self.dash = dash;
                    } else {
                        self.dash.clear();
                    }
                }
            }
            "stroke-dashoffset" => {
                self.dash_offset = parse_length(value, line, "stroke-dashoffset")?;
            }
            "color" => {
                if value.eq_ignore_ascii_case("currentcolor") {
                    // `color:currentColor` computes to the inherited color.
                } else if value.eq_ignore_ascii_case("transparent") {
                    self.color = BLACK;
                    self.color_alpha = 0.0;
                } else if let Some((color, alpha)) = parse_color(value, line)? {
                    self.color = color;
                    self.color_alpha = alpha;
                }
            }
            "display" => {
                self.display_none = value.eq_ignore_ascii_case("none");
            }
            "visibility" => match keyword.as_str() {
                "hidden" | "collapse" => self.visibility_hidden = true,
                "visible" => self.visibility_hidden = false,
                _ => {}
            },
            "marker-start" | "marker-mid" | "marker-end" => {
                let index = match name {
                    "marker-start" => 0,
                    "marker-mid" => 1,
                    _ => 2,
                };
                self.markers[index] = fragment_reference(value, line, "marker")?;
            }
            "overflow" => {
                self.overflow_hidden = match keyword.as_str() {
                    "visible" => false,
                    "hidden" => true,
                    _ => return Err(unsupported(line, "overflow value (use visible or hidden)")),
                };
            }
            _ => {}
        }
        Ok(())
    }
}

/// All fragment paint references share one URL grammar and external-refusal
/// boundary, while retaining the property name in value diagnostics.
fn fragment_reference(
    value: &str,
    line: usize,
    property: &str,
) -> Result<Option<String>, SvgError> {
    match parse_paint(value, line)? {
        Some((PaintInput::None, _)) => Ok(None),
        Some((PaintInput::Url(id), _)) => Ok(Some(id)),
        _ => Err(malformed(
            line,
            format!("{property} reference must be none or url(#id)"),
        )),
    }
}

/// Parse a `fill`/`stroke` value: `Ok(None)` = `inherit` (keep parent);
/// otherwise the paint plus an alpha multiplier.
fn parse_paint(text: &str, line: usize) -> Result<Option<(PaintInput, f64)>, SvgError> {
    let t = text.trim();
    if t.eq_ignore_ascii_case("inherit") {
        return Ok(None);
    }
    if t.eq_ignore_ascii_case("none") {
        return Ok(Some((PaintInput::None, 1.0)));
    }
    if t.eq_ignore_ascii_case("currentcolor") {
        return Ok(Some((PaintInput::CurrentColor, 1.0)));
    }
    if t.eq_ignore_ascii_case("context-fill") {
        return Ok(Some((PaintInput::ContextFill, 1.0)));
    }
    if t.eq_ignore_ascii_case("context-stroke") {
        return Ok(Some((PaintInput::ContextStroke, 1.0)));
    }
    if t.eq_ignore_ascii_case("transparent") {
        return Ok(Some((PaintInput::Color(BLACK, 0.0), 0.0)));
    }
    if t.get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("url("))
    {
        let rest = &t[4..];
        let inner = rest
            .strip_suffix(')')
            .ok_or_else(|| malformed(line, "malformed url() paint"))?;
        let inner = inner.trim().trim_matches('"').trim_matches('\'').trim();
        let id = inner
            .strip_prefix('#')
            .ok_or_else(|| SvgError::ExternalRef {
                line,
                reference: inner.to_owned(),
            })?;
        if id.is_empty() {
            return Err(malformed(line, "url() paint with an empty fragment"));
        }
        return Ok(Some((PaintInput::Url(id.to_owned()), 1.0)));
    }
    let (color, alpha) = parse_color(t, line)?
        .ok_or_else(|| malformed(line, "unreachable: inherit handled above"))?;
    Ok(Some((PaintInput::Color(color, alpha), alpha)))
}

// ------------------------------------------------------------- path data

/// A QuadPath under construction with the document's command budget.
struct PathSink<'a> {
    path: QuadPath,
    markers: Option<marker_path::MarkerPath>,
    line: usize,
    commands: &'a mut usize,
    limit: usize,
    point_limit: usize,
    tolerance: f64,
}

impl PathSink<'_> {
    fn count(&mut self) -> Result<(), SvgError> {
        *self.commands += 1;
        if *self.commands > self.limit {
            return Err(SvgError::TooManyCommands { limit: self.limit });
        }
        Ok(())
    }

    fn move_to(&mut self, x: f64, y: f64) {
        self.path.start_new_path([x, y, 0.0]);
        if let Some(markers) = &mut self.markers {
            markers.move_to([x, y]);
        }
    }

    fn line_to(&mut self, x: f64, y: f64) -> Result<(), SvgError> {
        self.path.add_line_to([x, y, 0.0], false).map_err(geom)?;
        if let Some(markers) = &mut self.markers {
            markers.line_to([x, y]);
        }
        Ok(())
    }

    fn quad_to(&mut self, hx: f64, hy: f64, x: f64, y: f64) -> Result<(), SvgError> {
        // An authored handle is curve data even when it lies within the
        // point-equality tolerance of the start anchor (BN-13).
        self.path
            .add_authored_quadratic_bezier_curve_to([hx, hy, 0.0], [x, y, 0.0])
            .map_err(geom)?;
        if let Some(markers) = &mut self.markers {
            markers.quad_to([hx, hy], [x, y]);
        }
        Ok(())
    }

    fn cubic_to(&mut self, h1: (f64, f64), h2: (f64, f64), to: (f64, f64)) -> Result<(), SvgError> {
        self.path
            .add_cubic_bezier_curve_to_with_tolerance(
                [h1.0, h1.1, 0.0],
                [h2.0, h2.1, 0.0],
                [to.0, to.1, 0.0],
                self.tolerance,
            )
            .map_err(geom)?;
        if let Some(markers) = &mut self.markers {
            markers.cubic_to([h1.0, h1.1], [h2.0, h2.1], [to.0, to.1]);
        }
        Ok(())
    }

    fn close(&mut self) -> Result<(), SvgError> {
        if !self.path.has_points() {
            return Err(malformed(self.line, "close command with no open subpath"));
        }
        self.path.close_path(false).map_err(geom)?;
        if let Some(markers) = &mut self.markers {
            markers.close();
        }
        Ok(())
    }
}

/// A cursor over path-data bytes with the SVG number grammar.
struct PathCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
    line: usize,
}

impl PathCursor<'_> {
    fn at_end(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    /// Separators: whitespace and commas, in any combination (a documented
    /// leniency over the strict one-comma grammar).
    fn skip_separators(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_whitespace() || b == b',' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    /// Parse one SVG number. `Ok(None)` when the next token is not a
    /// number (a command letter or the end).
    fn number(&mut self) -> Result<Option<f64>, SvgError> {
        self.skip_separators();
        let start = self.pos;
        let Some(&b) = self.bytes.get(self.pos) else {
            return Ok(None);
        };
        if !(b == b'+' || b == b'-' || b == b'.' || b.is_ascii_digit()) {
            return Ok(None);
        }
        let end = self.pos + number_prefix_end(self.text_tail());
        if end == self.pos {
            return Ok(None);
        }
        self.pos = end;
        let piece = std::str::from_utf8(&self.bytes[start..end])
            .map_err(|_| malformed(self.line, "invalid UTF-8 in path data"))?;
        let n: f64 = piece.parse().map_err(|_| {
            malformed(
                self.line,
                format!("path coordinate {piece:?} is not a number"),
            )
        })?;
        if !n.is_finite() {
            return Err(SvgError::NonFinite {
                line: self.line,
                context: "path data",
            });
        }
        Ok(Some(n))
    }

    fn text_tail(&self) -> &str {
        // Path data is an attribute value: already UTF-8.
        std::str::from_utf8(&self.bytes[self.pos..]).unwrap_or("")
    }

    fn need_number(&mut self) -> Result<f64, SvgError> {
        self.number()?
            .ok_or_else(|| malformed(self.line, "expected a coordinate in path data"))
    }

    fn pair(&mut self) -> Result<(f64, f64), SvgError> {
        let x = self.need_number()?;
        let y = self.need_number()?;
        Ok((x, y))
    }

    fn flag(&mut self) -> Result<bool, SvgError> {
        self.skip_separators();
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                Ok(false)
            }
            Some(b'1') => {
                self.pos += 1;
                Ok(true)
            }
            Some(b) if b.is_ascii_digit() => Err(malformed(self.line, "arc flags must be 0 or 1")),
            _ => Err(malformed(self.line, "expected an arc flag in path data")),
        }
    }
}

/// Half the difference without overflowing the full chord. FastTwoSum's
/// residual tells us when this half-span is exact even after translation.
fn half_span(a: f64, b: f64) -> (f64, bool) {
    let (x, y) = (0.5 * a, -0.5 * b);
    let sum = x + y;
    let (big, small) = if x.abs() >= y.abs() { (x, y) } else { (y, x) };
    (sum, sum - big == small && x + x == a && y + y == -b)
}

/// SVG F.6.5 in unit-circle coordinates, followed by tangent quadratics
/// whose radial error is bounded *against the ellipse itself*.
#[allow(clippy::too_many_arguments)]
fn arc_to(
    sink: &mut PathSink,
    from: (f64, f64),
    mut rx: f64,
    mut ry: f64,
    rotation_deg: f64,
    large_arc: bool,
    sweep: bool,
    to: (f64, f64),
) -> Result<(), SvgError> {
    // F.6.4: zero radii or a coincident endpoint degrade to a line/nothing.
    if from.0 == to.0 && from.1 == to.1 {
        return Ok(());
    }
    if rx == 0.0 || ry == 0.0 {
        return sink.line_to(to.0, to.1);
    }
    rx = rx.abs();
    ry = ry.abs();
    let rotation = if rx == ry { 0.0 } else { rotation_deg % 360.0 };
    let (sin_phi, cos_phi) = match rotation {
        0.0 => (0.0, 1.0),
        90.0 | -270.0 => (1.0, 0.0),
        180.0 | -180.0 => (0.0, -1.0),
        270.0 | -90.0 => (-1.0, 0.0),
        degrees => {
            let radians = degrees.to_radians();
            (scalar::sin(radians), scalar::cos(radians))
        }
    };
    let (dx, exact_x) = half_span(from.0, to.0);
    let (dy, exact_y) = half_span(from.1, to.1);
    let cardinal_span = if from.1 == to.1 && exact_x && (sin_phi == 0.0 || cos_phi == 0.0) {
        Some((dx.abs(), if sin_phi == 0.0 { rx } else { ry }))
    } else if from.0 == to.0 && exact_y && (sin_phi == 0.0 || cos_phi == 0.0) {
        Some((dy.abs(), if sin_phi == 0.0 { ry } else { rx }))
    } else {
        None
    };
    // F.6.5.1: the primed (ellipse-aligned) coordinates of the start point.
    let x1p = cos_phi * dx + sin_phi * dy;
    let y1p = -sin_phi * dx + cos_phi * dy;
    // The half chord and center offset are orthogonal in the unit circle.
    // Normalizing here avoids both fourth powers of radii and division by
    // the square of a nearly coincident chord.
    let nx = x1p / rx;
    let ny = y1p / ry;
    let scale = nx.abs().max(ny.abs());
    let (x, y) = (nx / scale, ny / scale);
    let chord_norm = (x * x + y * y).sqrt();
    let half_chord = scale * chord_norm;
    if !half_chord.is_finite() || half_chord == 0.0 {
        return Err(geom(GeomError::ToleranceUnreachable { needed: usize::MAX }));
    }
    let direction = (x / chord_norm, y / chord_norm);
    if half_chord > 1.0 {
        rx *= half_chord;
        ry *= half_chord;
    }
    let corrected_diameter = half_chord > 1.0 + 8.0 * f64::EPSILON;
    let half_chord = half_chord.min(1.0);
    // For an exact cardinal chord, subtract the lengths before division.
    // Near a diameter this subtraction is exact by Sterbenz's lemma, and
    // for a diameter it gives zero exactly, without an ill-conditioned 1-h.
    let gap = cardinal_span.map_or(1.0 - half_chord, |(d, r)| (r - d).max(0.0) / r);
    let center_distance = (gap * (1.0 + half_chord)).sqrt();
    let sign = if large_arc == sweep { -1.0 } else { 1.0 };
    let u = (
        half_chord * direction.0 - sign * center_distance * direction.1,
        half_chord * direction.1 + sign * center_distance * direction.0,
    );
    let short_angle = 2.0 * scalar::atan2(half_chord, center_distance);
    let angle = if large_arc {
        std::f64::consts::TAU - short_angle
    } else {
        short_angle
    };
    let radius = rx.max(ry);
    if !radius.is_finite() {
        return Err(SvgError::NonFinite {
            line: sink.line,
            context: "arc parameterization",
        });
    }
    // Leave half the budget for f64 controls, including cancellation at the
    // authored origin. Near a diameter, rounding of the normalized chord
    // is amplified by d(sqrt(1 - chord²))/d(chord).
    let extent = radius * angle.min(1.0);
    let coordinate = from
        .0
        .abs()
        .max(from.1.abs())
        .max(to.0.abs())
        .max(to.1.abs());
    let conditioning = if corrected_diameter || cardinal_span.is_some() {
        1.0
    } else {
        center_distance.max(f64::EPSILON.sqrt())
    };
    let rounding = 32.0 * f64::EPSILON * coordinate + (32.0 * f64::EPSILON * extent) / conditioning;
    if rounding > 0.5 * sink.tolerance {
        return Err(geom(GeomError::ToleranceUnreachable { needed: usize::MAX }));
    }
    // For a tangent quadratic spanning 2a, its greatest radial excess is
    // at the midpoint: (1 - cos(a))² / (2 cos(a)). For 2a ≤ π/2 this is
    // ≤ (2a)^4 / 64. The ellipse map stretches distances by at most radius.
    let mut segments = (angle / std::f64::consts::FRAC_PI_2).ceil().max(1.0) as usize;
    let available = sink.point_limit.saturating_sub(sink.path.num_points()) / 2;
    let step = loop {
        if segments > available {
            return Err(SvgError::TooManyPoints {
                limit: sink.point_limit,
            });
        }
        let step = angle / segments as f64;
        let squared = step * step;
        if radius * (squared * squared / 64.0) <= 0.5 * sink.tolerance {
            break if sweep { step } else { -step };
        }
        segments *= 2;
    };
    // Evaluate relative to the authored start. On very shallow arcs,
    // adding an absolute ellipse center to its rotated radius cancels.
    let map_delta = |x: f64, y: f64| {
        let (x, y) = (rx * x, ry * y);
        (cos_phi * x - sin_phi * y, sin_phi * x + cos_phi * y)
    };
    let tangent = scalar::tan(step / 2.0);
    let mut start = [from.0, from.1, 0.0];
    for i in 0..segments {
        let t0 = step * i as f64;
        let (s, c) = (scalar::sin(t0), scalar::cos(t0));
        let (hx, hy) = map_delta(
            -tangent * (u.0 * s + u.1 * c),
            tangent * (u.0 * c - u.1 * s),
        );
        let handle = [start[0] + hx, start[1] + hy, 0.0];
        let end = if i + 1 == segments {
            [to.0, to.1, 0.0]
        } else {
            let t = step * (i + 1) as f64;
            let half_sine = scalar::sin(t / 2.0);
            let cosm1 = -2.0 * half_sine * half_sine;
            let sin = scalar::sin(t);
            let (dx, dy) = map_delta(u.0 * cosm1 - u.1 * sin, u.1 * cosm1 + u.0 * sin);
            [from.0 + dx, from.1 + dy, 0.0]
        };
        if !handle.iter().chain(&end).all(|v| v.is_finite()) {
            return Err(SvgError::NonFinite {
                line: sink.line,
                context: "arc controls",
            });
        }
        if handle == start || end == start {
            return Err(geom(GeomError::ToleranceUnreachable { needed: segments }));
        }
        sink.path.append_points(&[handle, end]).map_err(geom)?;
        start = end;
    }
    if let Some(markers) = &mut sink.markers {
        // Analytic endpoint tangents belong to the authored ellipse, not its
        // quadratic approximation. Normalize the tangent before rotation,
        // preserving a minor-axis tangent even when rx/ry underflows.
        let map_tangent = |v: (f64, f64)| -> Result<[f64; 2], SvgError> {
            let travel = if sweep { 1.0 } else { -1.0 };
            let (mut x, mut y) = (-rx * v.1, ry * v.0);
            let scale = x.abs().max(y.abs());
            if scale == 0.0 || !scale.is_finite() {
                // Products can overflow at huge radii or both underflow at
                // tiny radii; only then move the common scale into the radii.
                x = -(rx / radius) * v.1;
                y = (ry / radius) * v.0;
            }
            let scale = x.abs().max(y.abs());
            if scale == 0.0 || !scale.is_finite() {
                return Err(SvgError::NonFinite {
                    line: sink.line,
                    context: "arc marker tangent",
                });
            }
            let (x, y) = (travel * x / scale, travel * y / scale);
            let (x, y) = (cos_phi * x - sin_phi * y, sin_phi * x + cos_phi * y);
            let scale = x.abs().max(y.abs());
            let (x, y) = (x / scale, y / scale);
            let length = (x * x + y * y).sqrt();
            Ok([x / length, y / length])
        };
        let end_radius = (
            -half_chord * direction.0 - sign * center_distance * direction.1,
            -half_chord * direction.1 + sign * center_distance * direction.0,
        );
        markers.segment_to(
            [to.0, to.1],
            Some(map_tangent(u)?),
            Some(map_tangent(end_radius)?),
        );
    }
    Ok(())
}

/// Parse path data (`d`) into a QuadPath in path-local coordinates.
fn parse_path_data(
    d: &str,
    line: usize,
    commands: &mut usize,
    limit: usize,
    tolerance: f64,
    point_limit: usize,
) -> Result<QuadPath, SvgError> {
    parse_path_data_impl(d, line, commands, limit, tolerance, point_limit, false)
        .map(|(path, _)| path)
}

/// The same parser with authored vertices retained before curve conversion.
fn parse_path_data_with_markers(
    d: &str,
    line: usize,
    commands: &mut usize,
    limit: usize,
    tolerance: f64,
    point_limit: usize,
) -> Result<(QuadPath, Vec<marker_path::MarkerSite>), SvgError> {
    parse_path_data_impl(d, line, commands, limit, tolerance, point_limit, true)
}

fn parse_path_data_impl(
    d: &str,
    line: usize,
    commands: &mut usize,
    limit: usize,
    tolerance: f64,
    point_limit: usize,
    track_markers: bool,
) -> Result<(QuadPath, Vec<marker_path::MarkerSite>), SvgError> {
    let mut sink = PathSink {
        path: QuadPath::new(),
        markers: track_markers.then(marker_path::MarkerPath::default),
        line,
        commands,
        limit,
        point_limit,
        tolerance,
    };
    let mut cursor = PathCursor {
        bytes: d.as_bytes(),
        pos: 0,
        line,
    };
    let mut cmd = 0u8;
    let mut prev = 0u8;
    let mut cur = (0.0, 0.0);
    let mut sub_start = (0.0, 0.0);
    let mut last_cubic_ctrl: Option<(f64, f64)> = None;
    let mut last_quad_ctrl: Option<(f64, f64)> = None;
    loop {
        cursor.skip_separators();
        if cursor.at_end() {
            break;
        }
        if let Some(b) = cursor.peek() {
            if b.is_ascii_alphabetic() {
                cmd = b;
                cursor.pos += 1;
            } else if cmd == 0 {
                return Err(malformed(line, "path data must begin with a command"));
            }
        }
        sink.count()?;
        let relative = cmd.is_ascii_lowercase();
        let abs = |v: (f64, f64)| -> (f64, f64) {
            if relative {
                (cur.0 + v.0, cur.1 + v.1)
            } else {
                v
            }
        };
        match cmd.to_ascii_uppercase() {
            b'M' => {
                let to = abs(cursor.pair()?);
                sink.move_to(to.0, to.1);
                cur = to;
                sub_start = to;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'L' => {
                let to = abs(cursor.pair()?);
                sink.line_to(to.0, to.1)?;
                cur = to;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'H' => {
                let x = cursor.need_number()?;
                let to = (if relative { cur.0 + x } else { x }, cur.1);
                sink.line_to(to.0, to.1)?;
                cur = to;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'V' => {
                let y = cursor.need_number()?;
                let to = (cur.0, if relative { cur.1 + y } else { y });
                sink.line_to(to.0, to.1)?;
                cur = to;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'C' => {
                let h1 = abs(cursor.pair()?);
                let h2 = abs(cursor.pair()?);
                let to = abs(cursor.pair()?);
                sink.cubic_to(h1, h2, to)?;
                last_cubic_ctrl = Some(h2);
                last_quad_ctrl = None;
                cur = to;
            }
            b'S' => {
                let h1 = if matches!(prev, b'C' | b'S') {
                    last_cubic_ctrl.map_or(cur, |h| (2.0 * cur.0 - h.0, 2.0 * cur.1 - h.1))
                } else {
                    cur
                };
                let h2 = abs(cursor.pair()?);
                let to = abs(cursor.pair()?);
                sink.cubic_to(h1, h2, to)?;
                last_cubic_ctrl = Some(h2);
                last_quad_ctrl = None;
                cur = to;
            }
            b'Q' => {
                let h = abs(cursor.pair()?);
                let to = abs(cursor.pair()?);
                sink.quad_to(h.0, h.1, to.0, to.1)?;
                last_quad_ctrl = Some(h);
                last_cubic_ctrl = None;
                cur = to;
            }
            b'T' => {
                let h = if matches!(prev, b'Q' | b'T') {
                    last_quad_ctrl.map_or(cur, |h| (2.0 * cur.0 - h.0, 2.0 * cur.1 - h.1))
                } else {
                    cur
                };
                let to = abs(cursor.pair()?);
                sink.quad_to(h.0, h.1, to.0, to.1)?;
                last_quad_ctrl = Some(h);
                last_cubic_ctrl = None;
                cur = to;
            }
            b'A' => {
                let rx = cursor.need_number()?;
                let ry = cursor.need_number()?;
                let rotation = cursor.need_number()?;
                let large_arc = cursor.flag()?;
                let sweep = cursor.flag()?;
                let to = abs(cursor.pair()?);
                arc_to(&mut sink, cur, rx, ry, rotation, large_arc, sweep, to)?;
                cur = to;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'Z' => {
                sink.close()?;
                cur = sub_start;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            _ => {
                return Err(malformed(
                    line,
                    format!("unknown path command `{}`", cmd as char),
                ));
            }
        }
        if sink.path.num_points() > point_limit {
            return Err(SvgError::TooManyPoints { limit: point_limit });
        }
        prev = cmd.to_ascii_uppercase();
        // After a move's first pair, subsequent implicit pairs are lines.
        if cmd == b'M' {
            cmd = b'L';
        } else if cmd == b'm' {
            cmd = b'l';
        }
    }
    Ok((
        sink.path,
        sink.markers
            .map_or_else(Vec::new, marker_path::MarkerPath::finish),
    ))
}

// ------------------------------------------------------------ basic shapes

/// A unit-circle arc of `angle` from `start_angle`, under the one arc-density
/// rule (BN-09), mapped onto an axis-aligned ellipse of radii `rx`, `ry`
/// about `(cx, cy)`.
fn ellipse_arc(
    cx: f64,
    cy: f64,
    rx: f64,
    ry: f64,
    start_angle: f64,
    angle: f64,
    n_components: Option<usize>,
) -> Result<Vec<Vec3>, SvgError> {
    let arc =
        QuadPath::try_arc(start_angle, angle, 1.0, [0.0, 0.0, 0.0], n_components).map_err(geom)?;
    Ok(arc
        .points()
        .iter()
        .map(|p| [cx + rx * p[0], cy + ry * p[1], 0.0])
        .collect())
}

/// A full ellipse as the Reference's SVGMobject builds it: `Circle(radius=rx)`
/// stretched to `2 ry` and moved to the centre (svg_mobject.py
/// `ellipse_to_mobject`), so it starts at `(cx + rx, cy)` and carries the
/// Circle's arc density (fm-5rlu).
fn ellipse_path(cx: f64, cy: f64, rx: f64, ry: f64) -> Result<QuadPath, SvgError> {
    let mut path = QuadPath::new();
    path.add_subpath(&ellipse_arc(
        cx,
        cy,
        rx,
        ry,
        0.0,
        std::f64::consts::TAU,
        None,
    )?)
    .map_err(geom)?;
    Ok(path)
}

/// A rectangle as the Reference's SVGMobject builds it (svg_mobject.py
/// `rect_to_mobject`), in the document's user space before its y flip:
/// `Rectangle`, the polygon UR, UL, DL, DR of the coordinates as given, or,
/// when `rx` and `ry` are positive, `RoundedRectangle`, which starts on the
/// right edge and turns each corner, UR first, with a two-component arc
/// (`Polygon.round_corners`). Write traces the shape from the same vertex as
/// the Reference (fm-5rlu).
fn rect_path(x: f64, y: f64, w: f64, h: f64, rx: f64, ry: f64) -> Result<QuadPath, SvgError> {
    let mut path = QuadPath::new();
    if rx <= 0.0 || ry <= 0.0 {
        path.start_new_path([x + w, y + h, 0.0]);
        for corner in [[x, y + h, 0.0], [x, y, 0.0], [x + w, y, 0.0]] {
            path.add_line_to(corner, false).map_err(geom)?;
        }
        path.close_path(false).map_err(geom)?;
        return Ok(path);
    }
    let rx = rx.min(w / 2.0);
    let ry = ry.min(h / 2.0);
    let quarter = std::f64::consts::FRAC_PI_2;
    let corners = [
        (x + w - rx, y + h - ry),
        (x + rx, y + h - ry),
        (x + rx, y + ry),
        (x + w - rx, y + ry),
    ];
    let mut arcs = Vec::with_capacity(corners.len());
    for (index, (cx, cy)) in corners.into_iter().enumerate() {
        #[allow(clippy::cast_precision_loss)]
        let start = quarter * index as f64;
        arcs.push(ellipse_arc(cx, cy, rx, ry, start, quarter, Some(2))?);
    }
    for (index, arc) in arcs.iter().enumerate() {
        path.add_subpath(arc).map_err(geom)?;
        let next = &arcs[(index + 1) % arcs.len()];
        path.add_line_to(next[0], false).map_err(geom)?;
    }
    Ok(path)
}

// -------------------------------------------------------------- transforms

/// Parse a `transform` list, composed in document order.
fn parse_transform(text: &str, line: usize) -> Result<Affine, SvgError> {
    let bytes = text.as_bytes();
    let mut pos = 0;
    let mut result = Affine::IDENTITY;
    loop {
        while pos < bytes.len() && (bytes[pos].is_ascii_whitespace() || bytes[pos] == b',') {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let name_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_alphabetic() {
            pos += 1;
        }
        if pos == name_start {
            return Err(malformed(line, "expected a transform function name"));
        }
        let name = &text[name_start..pos];
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if bytes.get(pos) != Some(&b'(') {
            return Err(malformed(line, format!("transform `{name}` missing `(`")));
        }
        pos += 1;
        let close = text[pos..]
            .find(')')
            .ok_or_else(|| malformed(line, format!("transform `{name}` missing `)`")))?;
        let args = parse_number_list(&text[pos..pos + close], line, "transform")?;
        pos += close + 1;
        let step = match name {
            "matrix" => {
                if args.len() != 6 {
                    return Err(malformed(line, "matrix() takes 6 arguments"));
                }
                Affine {
                    a: args[0],
                    b: args[1],
                    c: args[2],
                    d: args[3],
                    e: args[4],
                    f: args[5],
                }
            }
            "translate" => {
                if args.len() > 2 || args.is_empty() {
                    return Err(malformed(line, "translate() takes 1 or 2 arguments"));
                }
                Affine::translate(args[0], args.get(1).copied().unwrap_or(0.0))
            }
            "scale" => {
                if args.len() > 2 || args.is_empty() {
                    return Err(malformed(line, "scale() takes 1 or 2 arguments"));
                }
                Affine::scale(args[0], args.get(1).copied().unwrap_or(args[0]))
            }
            "rotate" => match args.len() {
                1 => Affine::rotate(args[0]),
                3 => Affine::translate(args[1], args[2])
                    .then(Affine::rotate(args[0]))
                    .then(Affine::translate(-args[1], -args[2])),
                _ => return Err(malformed(line, "rotate() takes 1 or 3 arguments")),
            },
            "skewX" => {
                if args.len() != 1 {
                    return Err(malformed(line, "skewX() takes 1 argument"));
                }
                Affine::skew_x(args[0])
            }
            "skewY" => {
                if args.len() != 1 {
                    return Err(malformed(line, "skewY() takes 1 argument"));
                }
                Affine::skew_y(args[0])
            }
            other => {
                return Err(malformed(
                    line,
                    format!("unknown transform function `{other}`"),
                ));
            }
        };
        result = result.then(step);
        if !result.is_finite() {
            return Err(SvgError::NonFinite {
                line,
                context: "transform",
            });
        }
    }
    Ok(result)
}

// ------------------------------------------------------------ viewBox math

/// `preserveAspectRatio` alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParAlign {
    None,
    Min,
    Mid,
    Max,
}

/// Parse `preserveAspectRatio` into ((x-align, y-align), slice).
fn parse_par(
    text: Option<&str>,
    line: usize,
) -> Result<((ParAlign, ParAlign, bool), bool), SvgError> {
    let Some(text) = text else {
        return Ok(((ParAlign::Mid, ParAlign::Mid, true), false));
    };
    let mut tokens = text.split_ascii_whitespace();
    let mut first = tokens.next();
    if first == Some("defer") {
        first = tokens.next();
    }
    let align = match first {
        None => "xMidYMid",
        Some(a) => a,
    };
    let parsed = match align {
        "none" => (ParAlign::None, ParAlign::None, false),
        "xMinYMin" => (ParAlign::Min, ParAlign::Min, true),
        "xMidYMin" => (ParAlign::Mid, ParAlign::Min, true),
        "xMaxYMin" => (ParAlign::Max, ParAlign::Min, true),
        "xMinYMid" => (ParAlign::Min, ParAlign::Mid, true),
        "xMidYMid" => (ParAlign::Mid, ParAlign::Mid, true),
        "xMaxYMid" => (ParAlign::Max, ParAlign::Mid, true),
        "xMinYMax" => (ParAlign::Min, ParAlign::Max, true),
        "xMidYMax" => (ParAlign::Mid, ParAlign::Max, true),
        "xMaxYMax" => (ParAlign::Max, ParAlign::Max, true),
        other => {
            return Err(malformed(
                line,
                format!("unknown preserveAspectRatio align {other:?}"),
            ));
        }
    };
    let slice = match tokens.next() {
        None => false,
        Some("meet") => false,
        Some("slice") => true,
        Some(other) => {
            return Err(malformed(
                line,
                format!("unknown preserveAspectRatio value {other:?}"),
            ));
        }
    };
    Ok((parsed, slice))
}

/// The viewBox → viewport mapping under `preserveAspectRatio`.
fn viewbox_affine(
    view_box: Option<[f64; 4]>,
    vp: Viewport,
    par: Option<&str>,
    line: usize,
) -> Result<Affine, SvgError> {
    let Some(vb) = view_box else {
        return Ok(Affine::IDENTITY);
    };
    let ((ax, ay, uniform), slice) = parse_par(par, line)?;
    let sx = vp.width / vb[2];
    let sy = vp.height / vb[3];
    if !uniform {
        return Ok(Affine {
            a: sx,
            b: 0.0,
            c: 0.0,
            d: sy,
            e: -vb[0] * sx,
            f: -vb[1] * sy,
        });
    }
    let s = if slice { sx.max(sy) } else { sx.min(sy) };
    let extra_x = vp.width - vb[2] * s;
    let extra_y = vp.height - vb[3] * s;
    let tx = match ax {
        ParAlign::Min => 0.0,
        ParAlign::Mid => extra_x / 2.0,
        ParAlign::Max | ParAlign::None => extra_x,
    };
    let ty = match ay {
        ParAlign::Min => 0.0,
        ParAlign::Mid => extra_y / 2.0,
        ParAlign::Max | ParAlign::None => extra_y,
    };
    Ok(Affine {
        a: s,
        b: 0.0,
        c: 0.0,
        d: s,
        e: tx - vb[0] * s,
        f: ty - vb[1] * s,
    })
}

/// Parse a `viewBox` value: four numbers, width and height positive.
fn parse_viewbox(text: Option<&str>, line: usize) -> Result<Option<[f64; 4]>, SvgError> {
    let Some(text) = text else {
        return Ok(None);
    };
    let numbers = parse_number_list(text, line, "viewBox")?;
    if numbers.len() != 4 {
        return Err(malformed(line, "viewBox takes exactly 4 numbers"));
    }
    if numbers[2] <= 0.0 || numbers[3] <= 0.0 {
        return Err(malformed(line, "viewBox width and height must be positive"));
    }
    Ok(Some([numbers[0], numbers[1], numbers[2], numbers[3]]))
}

// ------------------------------------------------------------- interpreter

/// All geometry enters through the same parser. Clip silhouettes discard paint
/// roles; bounds include hidden geometry without evaluating clipping effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CollectionMode {
    Paint,
    Clip,
    Bounds,
}

/// The document interpreter: resolves the tree into [`SvgShape`]s under the
/// declared budgets.
struct Interpreter<'a, 'tree> {
    limits: &'a SvgLimits,
    tolerance: f64,
    ids: HashMap<String, &'tree Element>,
    reference_paths: HashMap<&'tree str, Vec<&'tree Element>>,
    marker_styles: HashMap<String, Style>,
    definition_defaults: Style,
    context_paints: Option<markers::ContextPaints>,
    clip_remaining: crate::BooleanLimits,
    collection_mode: CollectionMode,
    render_depth: usize,
    commands: usize,
    points: usize,
    expansions: usize,
    use_stack: Vec<String>,
    shapes: Vec<SvgShape>,
    stylesheet: StyleSheet,
    css_path: Vec<CssSubject<'tree>>,
    css_scope: usize,
    css_work: CssWork,
}

impl<'a, 'tree> Interpreter<'a, 'tree> {
    fn new(limits: &'a SvgLimits, root: &'tree Element, tolerance: f64) -> Self {
        let mut ids = HashMap::new();
        collect_ids(root, &mut ids);
        let reference_paths = markers::collect_paths(root, &ids);
        Self {
            limits,
            tolerance,
            ids,
            reference_paths,
            marker_styles: HashMap::new(),
            definition_defaults: Style::default(),
            context_paints: None,
            clip_remaining: limits.clip_limits,
            collection_mode: CollectionMode::Paint,
            render_depth: 1,
            commands: 0,
            points: 0,
            expansions: 0,
            use_stack: Vec::new(),
            shapes: Vec::new(),
            stylesheet: StyleSheet::default(),
            css_path: Vec::new(),
            css_scope: 0,
            css_work: CssWork::new(limits.max_css_match_work),
        }
    }

    fn document(
        mut self,
        root: &'tree Element,
        defaults: &SvgStyleDefaults,
    ) -> Result<SvgDocument, SvgError> {
        let line = root.line;
        if local_name(&root.name) != "svg" {
            return Err(malformed(
                line,
                format!("root element is `<{}>`, not `<svg>`", root.name),
            ));
        }
        self.check_refusals(root)?;
        self.stylesheet.collect(root, self.limits)?;
        self.definition_defaults = defaults.style.clone();
        let view_box = parse_viewbox(attr(root, "viewBox"), line)?;
        let width = root_dimension(root, "width", view_box.map(|vb| vb[2]), line)?;
        let height = root_dimension(root, "height", view_box.map(|vb| vb[3]), line)?;
        if width <= 0.0 || height <= 0.0 {
            return Err(malformed(line, "svg viewport must have positive size"));
        }
        let vp = Viewport { width, height };
        let viewbox = viewbox_affine(view_box, vp, attr(root, "preserveAspectRatio"), line)?;
        let affine = match attr(root, "transform") {
            Some(value) => parse_transform(value, line)?.then(viewbox),
            None => viewbox,
        };
        let mut style = defaults.style.clone();
        self.push_css_subject(root)?;
        style.cascade(root, &self.stylesheet, &self.css_path, &mut self.css_work)?;
        if !style.display_none {
            self.render_scope_content(root, affine, &style, vp.user_space(view_box), None)?;
        }
        Ok(SvgDocument {
            width,
            height,
            view_box,
            shapes: self.shapes,
        })
    }

    /// Render each child element in order.
    fn render_children(
        &mut self,
        el: &'tree Element,
        affine: Affine,
        style: &Style,
        vp: Viewport,
    ) -> Result<(), SvgError> {
        for child in &el.children {
            self.render_element(child, affine, style, vp, None)?;
        }
        Ok(())
    }

    /// Capture temporary geometry without publishing it into the caller's
    /// shape stream. Successful captures retain their point reservation until
    /// the consumer releases them; traversal and work counters never roll back.
    fn capture_children(
        &mut self,
        el: &'tree Element,
        affine: Affine,
        style: &Style,
        vp: Viewport,
        mode: CollectionMode,
    ) -> Result<Vec<SvgShape>, SvgError> {
        let old_shapes = std::mem::take(&mut self.shapes);
        let old_mode = std::mem::replace(&mut self.collection_mode, mode);
        let old_points = self.points;
        let result = self.render_children(el, affine, style, vp);
        let captured = std::mem::replace(&mut self.shapes, old_shapes);
        self.collection_mode = old_mode;
        match result {
            Ok(()) => Ok(captured),
            Err(error) => {
                self.points = old_points;
                Err(error)
            }
        }
    }

    /// The named-refusal checks that apply to every element, wherever it
    /// appears: remote references and the rejected attribute features.
    fn check_refusals(&self, el: &Element) -> Result<(), SvgError> {
        for (raw_name, value) in &el.attrs {
            let name = local_name(raw_name);
            match name {
                "href" => {
                    if !value.trim_start().starts_with('#') {
                        return Err(SvgError::ExternalRef {
                            line: el.line,
                            reference: value.clone(),
                        });
                    }
                }
                "mask" => {
                    if value.trim() != "none" {
                        return Err(SvgError::UnsupportedFeature {
                            line: el.line,
                            feature: "mask".to_owned(),
                        });
                    }
                }
                "filter" => {
                    return Err(SvgError::UnsupportedFeature {
                        line: el.line,
                        feature: "filter".to_owned(),
                    });
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn push_css_subject(&mut self, el: &'tree Element) -> Result<(), SvgError> {
        if !self.stylesheet.rules.is_empty() {
            let lookup_cost = el.attrs.iter().fold(0usize, |cost, (name, _)| {
                cost.saturating_add(name.len()).saturating_add(1)
            });
            self.css_work.charge(lookup_cost.saturating_mul(2))?;
            self.css_path.push(CssSubject {
                tag: local_name(&el.name),
                id: attr(el, "id"),
                classes: attr(el, "class").unwrap_or(""),
            });
        }
        Ok(())
    }

    fn render_element(
        &mut self,
        el: &'tree Element,
        affine: Affine,
        parent: &Style,
        vp: Viewport,
        use_host: Option<&Element>,
    ) -> Result<(), SvgError> {
        let depth = self.render_depth.saturating_add(1);
        if depth > self.limits.max_depth {
            return Err(SvgError::TooDeep {
                depth,
                limit: self.limits.max_depth,
            });
        }
        self.render_depth = depth;
        let result = self.push_css_subject(el).and_then(|()| {
            let result = self.render_scoped_element(el, affine, parent, vp, use_host);
            self.css_path.pop();
            result
        });
        self.render_depth -= 1;
        result
    }

    fn render_scoped_element(
        &mut self,
        el: &'tree Element,
        affine: Affine,
        parent: &Style,
        vp: Viewport,
        use_host: Option<&Element>,
    ) -> Result<(), SvgError> {
        let line = el.line;
        let name = local_name(el.name.as_str());
        self.check_refusals(el)?;
        if matches!(name, "style" | "marker" | "clipPath")
            || (name == "symbol" && use_host.is_none())
        {
            // Definitions do not draw in the ordinary document traversal.
            return Ok(());
        }
        self.css_work.charge(parent.payload_work())?;
        let mut style = parent.clone();
        style.cascade(
            el,
            &self.stylesheet,
            &self.css_path[self.css_scope..],
            &mut self.css_work,
        )?;
        if style.display_none {
            return Ok(());
        }
        if self.collection_mode != CollectionMode::Paint {
            // Markers and paint roles are not part of a clipping silhouette or
            // an object's geometry bounds. Keep the cascaded clip-rule intact.
            style.markers = [None, None, None];
        }
        // The element's own transform composes after its parent's.
        let element_transform = match attr(el, "transform") {
            Some(t) => parse_transform(t, line)?,
            None => Affine::IDENTITY,
        };
        let mut affine = affine.then(element_transform);
        let mut vp = vp;
        if matches!(name, "svg" | "symbol") {
            let view_box = parse_viewbox(attr(el, "viewBox"), line)?;
            let size = Viewport {
                width: viewport_dimension(el, use_host, "width", vp.width)?,
                height: viewport_dimension(el, use_host, "height", vp.height)?,
            };
            if size.width == 0.0 || size.height == 0.0 {
                return Ok(());
            }
            let x = opt_length(el, "x", vp, Viewport::x, line)?.unwrap_or(0.0);
            let y = opt_length(el, "y", vp, Viewport::y, line)?.unwrap_or(0.0);
            let mut map = viewbox_affine(view_box, size, attr(el, "preserveAspectRatio"), line)?;
            vp = size.user_space(view_box);
            if name == "symbol" {
                if let Some(rx) = symbol_anchor(el, "refX", vp.width)? {
                    map.e = -map.a * rx;
                }
                if let Some(ry) = symbol_anchor(el, "refY", vp.height)? {
                    map.f = -map.d * ry;
                }
            }
            affine = affine.then(Affine::translate(x, y).then(map));
        } else if name == "use" {
            // SVG2 includes use's x/y in its own user coordinate system,
            // including the coordinate system of an attached clipping path.
            let x = opt_length(el, "x", vp, Viewport::x, line)?.unwrap_or(0.0);
            let y = opt_length(el, "y", vp, Viewport::y, line)?.unwrap_or(0.0);
            affine = affine.then(Affine::translate(x, y));
        }
        self.render_scope_content(el, affine, &style, vp, use_host)
    }

    fn render_scope_content(
        &mut self,
        el: &'tree Element,
        affine: Affine,
        style: &Style,
        vp: Viewport,
        use_host: Option<&Element>,
    ) -> Result<(), SvgError> {
        let first_shape = self.shapes.len();
        let clip = style
            .clip_path
            .as_deref()
            .filter(|_| self.collection_mode != CollectionMode::Bounds);
        let tolerance = self.tolerance;
        if clip.is_some() {
            self.tolerance *= 0.5;
            if self.tolerance == 0.0 {
                self.tolerance = tolerance;
                return Err(geom(GeomError::ToleranceUnreachable { needed: usize::MAX }));
            }
        }
        let result = self.render_content(el, affine, style, vp, use_host);
        self.tolerance = tolerance;
        result?;
        if let Some(id) = clip {
            self.apply_clip(id, first_shape, affine, style, vp, el.line)?;
        }
        Ok(())
    }

    fn render_content(
        &mut self,
        el: &'tree Element,
        affine: Affine,
        style: &Style,
        vp: Viewport,
        _use_host: Option<&Element>,
    ) -> Result<(), SvgError> {
        let line = el.line;
        let name = local_name(&el.name);
        if style.visibility_hidden
            && self.collection_mode != CollectionMode::Bounds
            && matches!(
                name,
                "path" | "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon"
            )
        {
            // Hidden shapes have no geometry to allocate or refine. Their
            // children still participate because visibility is inherited and
            // may be overridden, unlike display:none's subtree suppression.
            return self.render_children(el, affine, style, vp);
        }
        match name {
            "g" | "a" | "svg" | "symbol" | "marker" => {
                self.render_children(el, affine, style, vp)?;
            }
            "defs" | "title" | "desc" | "metadata" => {}
            "use" => self.render_use(el, affine, style, vp)?,
            "path" => {
                let d = attr(el, "d").ok_or_else(|| malformed(line, "path element without `d`"))?;
                let marked = style.markers.iter().any(Option::is_some);
                let parse = |tolerance, commands: &mut usize| {
                    if marked {
                        parse_path_data_with_markers(
                            d,
                            line,
                            commands,
                            self.limits.max_path_commands,
                            tolerance,
                            self.limits.max_output_points.saturating_sub(self.points),
                        )
                    } else {
                        parse_path_data(
                            d,
                            line,
                            commands,
                            self.limits.max_path_commands,
                            tolerance,
                            self.limits.max_output_points.saturating_sub(self.points),
                        )
                        .map(|path| (path, Vec::new()))
                    }
                };
                let commands_before = self.commands;
                let tolerance = affine.local_tolerance(self.tolerance, line)?;
                let mut result = parse(tolerance, &mut self.commands);
                if matches!(
                    result,
                    Err(SvgError::Geometry {
                        source: GeomError::ToleranceUnreachable { .. },
                    })
                ) && let Some(retry_tolerance) =
                    affine.minified_tolerance(self.tolerance, line)?
                    && retry_tolerance > tolerance
                {
                    // The failed attempt published neither geometry nor
                    // marker sites. Count authored commands once, retaining
                    // all original budgets for the single bounded retry.
                    self.commands = commands_before;
                    result = parse(retry_tolerance, &mut self.commands);
                }
                let (path, sites) = result.map_err(|error| match error {
                    SvgError::TooManyPoints { .. } => SvgError::TooManyPoints {
                        limit: self.limits.max_output_points,
                    },
                    other => other,
                })?;
                self.emit(path, SvgShapeKind::Path, affine, style, vp, line)?;
                self.render_markers(&sites, affine, style, vp, line)?;
                self.render_children(el, affine, style, vp)?;
            }
            "rect" => {
                let x = opt_length(el, "x", vp, Viewport::x, line)?.unwrap_or(0.0);
                let y = opt_length(el, "y", vp, Viewport::y, line)?.unwrap_or(0.0);
                let w = opt_length(el, "width", vp, Viewport::x, line)?
                    .ok_or_else(|| malformed(line, "rect without `width`"))?;
                let h = opt_length(el, "height", vp, Viewport::y, line)?
                    .ok_or_else(|| malformed(line, "rect without `height`"))?;
                if w < 0.0 || h < 0.0 {
                    return Err(malformed(line, "rect width/height must be non-negative"));
                }
                if w > 0.0 && h > 0.0 {
                    let rx = opt_length(el, "rx", vp, Viewport::x, line)?;
                    let ry = opt_length(el, "ry", vp, Viewport::y, line)?;
                    if rx.is_some_and(|v| v < 0.0) || ry.is_some_and(|v| v < 0.0) {
                        return Err(malformed(line, "rect rx/ry must be non-negative"));
                    }
                    let (rx, ry) = match (rx, ry) {
                        (Some(a), None) => (a, a),
                        (None, Some(b)) => (b, b),
                        (a, b) => (a.unwrap_or(0.0), b.unwrap_or(0.0)),
                    };
                    let kind = if rx > 0.0 && ry > 0.0 {
                        SvgShapeKind::RoundedRect
                    } else {
                        SvgShapeKind::Rect
                    };
                    self.emit(
                        rect_path(x, y, w, h, rx, ry)?,
                        kind,
                        affine,
                        style,
                        vp,
                        line,
                    )?;
                    if style.markers.iter().any(Option::is_some) {
                        let sites = marker_path::marker_sites_for_rect(x, y, w, h, rx, ry);
                        self.render_markers(&sites, affine, style, vp, line)?;
                    }
                }
                self.render_children(el, affine, style, vp)?;
            }
            "circle" => {
                let cx = opt_length(el, "cx", vp, Viewport::x, line)?.unwrap_or(0.0);
                let cy = opt_length(el, "cy", vp, Viewport::y, line)?.unwrap_or(0.0);
                if let Some(r) = opt_length(el, "r", vp, Viewport::other, line)? {
                    if r < 0.0 {
                        return Err(malformed(line, "circle radius must be non-negative"));
                    }
                    if r > 0.0 {
                        let path = ellipse_path(cx, cy, r, r)?;
                        self.emit(path, SvgShapeKind::Circle, affine, style, vp, line)?;
                        if style.markers.iter().any(Option::is_some) {
                            let sites = marker_path::marker_sites_for_ellipse(cx, cy, r, r);
                            self.render_markers(&sites, affine, style, vp, line)?;
                        }
                    }
                }
                self.render_children(el, affine, style, vp)?;
            }
            "ellipse" => {
                let cx = opt_length(el, "cx", vp, Viewport::x, line)?.unwrap_or(0.0);
                let cy = opt_length(el, "cy", vp, Viewport::y, line)?.unwrap_or(0.0);
                let rx = opt_length(el, "rx", vp, Viewport::x, line)?
                    .ok_or_else(|| malformed(line, "ellipse without `rx`"))?;
                let ry = opt_length(el, "ry", vp, Viewport::y, line)?
                    .ok_or_else(|| malformed(line, "ellipse without `ry`"))?;
                if rx < 0.0 || ry < 0.0 {
                    return Err(malformed(line, "ellipse radii must be non-negative"));
                }
                if rx > 0.0 && ry > 0.0 {
                    let path = ellipse_path(cx, cy, rx, ry)?;
                    self.emit(path, SvgShapeKind::Ellipse, affine, style, vp, line)?;
                    if style.markers.iter().any(Option::is_some) {
                        let sites = marker_path::marker_sites_for_ellipse(cx, cy, rx, ry);
                        self.render_markers(&sites, affine, style, vp, line)?;
                    }
                }
                self.render_children(el, affine, style, vp)?;
            }
            "line" => {
                let x1 = opt_length(el, "x1", vp, Viewport::x, line)?.unwrap_or(0.0);
                let y1 = opt_length(el, "y1", vp, Viewport::y, line)?.unwrap_or(0.0);
                let x2 = opt_length(el, "x2", vp, Viewport::x, line)?.unwrap_or(0.0);
                let y2 = opt_length(el, "y2", vp, Viewport::y, line)?.unwrap_or(0.0);
                let mut path = QuadPath::new();
                path.start_new_path([x1, y1, 0.0]);
                path.add_line_to([x2, y2, 0.0], false).map_err(geom)?;
                self.emit(path, SvgShapeKind::Line, affine, style, vp, line)?;
                if style.markers.iter().any(Option::is_some) {
                    let sites = marker_sites_for_polyline(&[[x1, y1], [x2, y2]], false);
                    self.render_markers(&sites, affine, style, vp, line)?;
                }
                self.render_children(el, affine, style, vp)?;
            }
            "polyline" | "polygon" => {
                let raw = attr(el, "points")
                    .ok_or_else(|| malformed(line, format!("{name} element without `points`")))?;
                let numbers = parse_number_list(raw, line, "points")?;
                if numbers.len() % 2 != 0 {
                    return Err(malformed(line, "points list has an odd number of values"));
                }
                if !numbers.is_empty() {
                    let mut path = QuadPath::new();
                    path.start_new_path([numbers[0], numbers[1], 0.0]);
                    let (pairs, _) = numbers[2..].as_chunks::<2>();
                    for pair in pairs {
                        path.add_line_to([pair[0], pair[1], 0.0], false)
                            .map_err(geom)?;
                    }
                    let kind = if name == "polygon" {
                        path.close_path(false).map_err(geom)?;
                        SvgShapeKind::Polygon
                    } else {
                        SvgShapeKind::Polyline
                    };
                    self.emit(path, kind, affine, style, vp, line)?;
                    if style.markers.iter().any(Option::is_some) {
                        let (vertices, _) = numbers.as_chunks::<2>();
                        let sites = marker_sites_for_polyline(vertices, name == "polygon");
                        self.render_markers(&sites, affine, style, vp, line)?;
                    }
                }
                self.render_children(el, affine, style, vp)?;
            }
            "mask" => return Err(unsupported(line, "mask")),
            "linearGradient" | "radialGradient" | "meshgradient" => {
                return Err(unsupported(line, "gradient"));
            }
            "pattern" | "hatch" => return Err(unsupported(line, "pattern")),
            other => return Err(unsupported(line, other)),
        }
        Ok(())
    }

    /// `use`: expand the referenced element in place, under the expansion
    /// budget, with cycle detection by name.
    fn render_use(
        &mut self,
        el: &'tree Element,
        affine: Affine,
        style: &Style,
        vp: Viewport,
    ) -> Result<(), SvgError> {
        let line = el.line;
        let href = attr(el, "href").ok_or_else(|| malformed(line, "use element without `href`"))?;
        let href = href.trim();
        // check_refusals already established the fragment-only rule.
        let id = href
            .strip_prefix('#')
            .ok_or_else(|| malformed(line, "use href is not a fragment"))?;
        if id.is_empty() {
            return Err(malformed(line, "use href with an empty fragment"));
        }
        if self.use_stack.iter().any(|open| open == id) {
            return Err(SvgError::Cycle { id: id.to_owned() });
        }
        let target = self
            .ids
            .get(id)
            .copied()
            .ok_or_else(|| SvgError::MissingReference {
                line,
                id: id.to_owned(),
            })?;
        self.admit_reference()?;
        self.use_stack.push(id.to_owned());
        // The instance inherits the host style, but selector ancestry starts
        // at the root of this use-element shadow tree.
        let old_scope = self.css_scope;
        self.css_scope = self.css_path.len();
        let result = self.render_element(target, affine, style, vp, Some(el));
        self.css_scope = old_scope;
        self.use_stack.pop();
        result
    }

    /// Apply the cascaded affine, resolve paints, and record the shape.
    fn emit(
        &mut self,
        path: QuadPath,
        kind: SvgShapeKind,
        affine: Affine,
        style: &Style,
        vp: Viewport,
        line: usize,
    ) -> Result<(), SvgError> {
        if !path.has_points()
            || (style.visibility_hidden && self.collection_mode != CollectionMode::Bounds)
        {
            return Ok(());
        }
        self.points = self
            .points
            .checked_add(path.num_points())
            .filter(|&count| count <= self.limits.max_output_points)
            .ok_or(SvgError::TooManyPoints {
                limit: self.limits.max_output_points,
            })?;
        let mut points: Vec<Vec3> = Vec::with_capacity(path.num_points());
        let mut maximum_rounding = 0.0_f64;
        for &p in path.points() {
            let (x, y) = affine.apply(p[0], p[1]);
            if !x.is_finite() || !y.is_finite() {
                return Err(SvgError::NonFinite {
                    line,
                    context: "transformed coordinate",
                });
            }
            maximum_rounding = maximum_rounding.max(affine.rounding_guard(p));
            if maximum_rounding > 0.5 * self.tolerance {
                return Err(geom(GeomError::ToleranceUnreachable { needed: usize::MAX }));
            }
            points.push([x, y, 0.0]);
        }
        let repair_displacement = repair_projected_path_handles(
            path.points(),
            &mut points,
            [0.0; 3],
            |value, positive| {
                if positive {
                    value.next_up()
                } else {
                    value.next_down()
                }
            },
            |direction| {
                [
                    affine.a * direction[0] + affine.c * direction[1],
                    affine.b * direction[0] + affine.d * direction[1],
                    0.0,
                ]
            },
        )
        .map_err(geom)?;
        // Nonidentity affines reserve half the viewport tolerance before
        // cubic conversion. Both their rounded arithmetic and any necessary
        // representable-handle repair spend that same remaining budget.
        if maximum_rounding + repair_displacement > 0.5 * self.tolerance {
            return Err(geom(GeomError::ToleranceUnreachable { needed: usize::MAX }));
        }
        let mut path = path;
        path.set_points(points).map_err(geom)?;
        if self.collection_mode != CollectionMode::Paint {
            self.shapes.push(SvgShape {
                path,
                kind,
                style: SvgStyle {
                    fill: Some(Paint::Color(BLACK)),
                    fill_opacity: 1.0,
                    fill_rule: style.clip_rule,
                    stroke: None,
                    stroke_width: 0.0,
                    stroke_opacity: 0.0,
                    line_cap: LineCap::Butt,
                    line_join: LineJoin::Miter,
                    miter_limit: 4.0,
                    stroke_dasharray: Vec::new(),
                    stroke_dashoffset: 0.0,
                    opacity: 1.0,
                },
            });
            return Ok(());
        }
        // Documented flattening: stroke geometry lengths scale by sqrt|det|.
        let scale = affine.stroke_scale(line)?;
        let fill = self.resolve_paint(&style.fill, style.color, line)?;
        let stroke = self.resolve_paint(&style.stroke, style.color, line)?;
        let fill_opacity = style.fill_opacity * self.paint_alpha(&style.fill, style.color_alpha);
        let stroke_opacity =
            style.stroke_opacity * self.paint_alpha(&style.stroke, style.color_alpha);
        self.css_work
            .charge(style.dash.len().saturating_mul(std::mem::size_of::<f64>()))?;
        self.shapes.push(SvgShape {
            path,
            style: SvgStyle {
                fill,
                fill_opacity,
                fill_rule: style.fill_rule,
                stroke,
                // Percentage lengths inherit as percentages. Each shape resolves
                // them in its nearest viewport before the affine scales them.
                stroke_width: vp.other(style.stroke_width) * scale,
                stroke_opacity,
                line_cap: style.line_cap,
                line_join: style.line_join,
                miter_limit: style.miter_limit,
                stroke_dasharray: style.dash.iter().map(|&d| vp.other(d) * scale).collect(),
                stroke_dashoffset: vp.other(style.dash_offset) * scale,
                opacity: style.opacity,
            },
            kind,
        });
        Ok(())
    }

    /// Resolve a paint input to an output paint: `currentColor` and
    /// `url(#…)` paint servers (gradients/patterns rejected by name).
    fn resolve_paint(
        &self,
        input: &PaintInput,
        color: Srgb,
        line: usize,
    ) -> Result<Option<Paint>, SvgError> {
        match input {
            PaintInput::None => Ok(None),
            PaintInput::Color(c, _) => Ok(Some(Paint::Color(*c))),
            PaintInput::CurrentColor => Ok(Some(Paint::Color(color))),
            PaintInput::ContextFill | PaintInput::ContextStroke => {
                let context = self
                    .context_paints
                    .ok_or_else(|| unsupported(line, "context paint outside a marker"))?;
                Ok(if matches!(input, PaintInput::ContextFill) {
                    context.fill.0
                } else {
                    context.stroke.0
                })
            }
            PaintInput::Url(id) => {
                let target = self.ids.get(id).ok_or_else(|| SvgError::MissingReference {
                    line,
                    id: id.clone(),
                })?;
                match local_name(target.name.as_str()) {
                    "linearGradient" | "radialGradient" | "meshgradient" => {
                        Err(unsupported(line, "gradient"))
                    }
                    "pattern" | "hatch" => Err(unsupported(line, "pattern")),
                    other => Err(malformed(
                        line,
                        format!("url(#{id}) names a `<{other}>`, which is not a paint server"),
                    )),
                }
            }
        }
    }
}

fn unsupported(line: usize, feature: &str) -> SvgError {
    SvgError::UnsupportedFeature {
        line,
        feature: feature.to_owned(),
    }
}

/// An optional length attribute, resolved against a viewport axis.
fn opt_length(
    el: &Element,
    name: &'static str,
    vp: Viewport,
    axis: fn(Viewport, Length) -> f64,
    line: usize,
) -> Result<Option<f64>, SvgError> {
    match attr(el, name) {
        Some(v) => Ok(Some(axis(vp, parse_length(v, line, name)?))),
        None => Ok(None),
    }
}

/// A use instance can override either dimension of its target independently.
/// Missing and automatic dimensions fall back first to the target, then to 100%.
fn viewport_dimension(
    target: &Element,
    host: Option<&Element>,
    name: &'static str,
    reference: f64,
) -> Result<f64, SvgError> {
    for el in host.into_iter().chain(std::iter::once(target)) {
        let Some(value) = attr(el, name) else {
            continue;
        };
        if value.trim().eq_ignore_ascii_case("auto") {
            continue;
        }
        let size = match parse_length(value, el.line, name)? {
            Length::User(n) => n,
            Length::Percent(p) => p * reference,
        };
        if !size.is_finite() {
            return Err(SvgError::NonFinite {
                line: el.line,
                context: name,
            });
        }
        if size < 0.0 {
            return Err(malformed(
                el.line,
                format!("viewport {name} must be non-negative"),
            ));
        }
        return Ok(size);
    }
    Ok(reference)
}

fn symbol_anchor(el: &Element, name: &'static str, extent: f64) -> Result<Option<f64>, SvgError> {
    let Some(value) = attr(el, name) else {
        return Ok(None);
    };
    let length = match (name, value.trim()) {
        ("refX", "left") | ("refY", "top") => Length::Percent(0.0),
        (_, "center") => Length::Percent(0.5),
        ("refX", "right") | ("refY", "bottom") => Length::Percent(1.0),
        _ => parse_length(value, el.line, name)?,
    };
    Ok(Some(match length {
        Length::User(value) => value,
        Length::Percent(fraction) => fraction * extent,
    }))
}

/// The root viewport dimension: the attribute (% resolves against the
/// viewBox dimension, the only reference a root viewport has), else the
/// viewBox dimension, else `default_size` (the 300/150 replaced-element
/// default).
fn root_dimension(
    root: &Element,
    name: &'static str,
    viewbox_dim: Option<f64>,
    line: usize,
) -> Result<f64, SvgError> {
    let default_size = if name == "width" { 300.0 } else { 150.0 };
    match attr(root, name) {
        Some(v) => match parse_length(v, line, name)? {
            Length::User(n) => Ok(n),
            Length::Percent(p) => viewbox_dim.map(|dim| p * dim).ok_or_else(|| {
                malformed(
                    line,
                    format!("percentage {name} without a viewBox to resolve against"),
                )
            }),
        },
        None => Ok(viewbox_dim.unwrap_or(default_size)),
    }
}

/// Index every element with an `id` (first occurrence wins — a documented
/// leniency for duplicate ids in the wild).
fn collect_ids<'tree>(el: &'tree Element, ids: &mut HashMap<String, &'tree Element>) {
    if let Some(id) = attr(el, "id") {
        ids.entry(id.to_owned()).or_insert(el);
    }
    for child in &el.children {
        collect_ids(child, ids);
    }
}

// ------------------------------------------------------------------ emit

/// Format one coordinate or scalar: Rust's shortest round-trip
/// representation, so re-parsing recovers the exact `f64` (SVG's exponent
/// notation covers the extreme magnitudes).
fn emit_number(value: f64) -> String {
    // Normalize -0.0 so emitted documents are stable byte-for-byte.
    let value = if value == 0.0 { 0.0 } else { value };
    format!("{value}")
}

/// `#rrggbb`, the hex form the importer's own color grammar accepts.
fn emit_paint(paint: &Paint) -> String {
    match paint {
        Paint::Color(color) => {
            let channel = |c: f64| ((c * 255.0).round().clamp(0.0, 255.0)) as u8;
            format!(
                "#{:02x}{:02x}{:02x}",
                channel(color.r),
                channel(color.g),
                channel(color.b)
            )
        }
    }
}

/// One subpath's `d` fragment: `M`, one `Q` per shared-anchor curve, and
/// `Z` when the subpath closes on its own start. The importer's
/// `close_path` is a no-op on an already-closed subpath, so `Z` re-imports
/// without adding a segment; an open subpath emits no `Z` and stays open.
///
/// # Panics
/// Never in practice: a shared-anchor slice has odd length by
/// construction, and the walk steps two from the first handle.
fn emit_subpath_data(subpath: &[Vec3]) -> String {
    let mut out = String::new();
    let first = subpath[0];
    out.push_str(&format!(
        "M {} {}",
        emit_number(first[0]),
        emit_number(first[1])
    ));
    let last_index = subpath.len() - 1;
    let mut index = 1;
    while index < last_index {
        let handle = subpath[index];
        let anchor = subpath[index + 1];
        out.push_str(&format!(
            " Q {} {} {} {}",
            emit_number(handle[0]),
            emit_number(handle[1]),
            emit_number(anchor[0]),
            emit_number(anchor[1])
        ));
        index += 2;
    }
    let last = subpath[last_index];
    let tolerance = 1e-9;
    let closed = (first[0] - last[0]).abs() <= tolerance && (first[1] - last[1]).abs() <= tolerance;
    if closed {
        out.push('Z');
    }
    out
}

/// The `d` attribute payload for one resolved shape path.
///
/// Subpath breaks (the shared-anchor null-curve encoding) are already
/// subpath boundaries, so each fragment is one `M`-rooted contour.
#[must_use]
pub fn emit_path_data(path: &QuadPath) -> String {
    let mut out = String::new();
    for subpath in path.subpaths() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&emit_subpath_data(subpath));
    }
    out
}

/// The presentation attributes for one resolved style, in a fixed order so
/// emitted documents are deterministic. Every attribute is written
/// explicitly — the round-trip never depends on the importer's defaults.
fn emit_style_attributes(style: &SvgStyle) -> String {
    let mut out = String::new();
    let mut attribute = |name: &str, value: String| {
        out.push_str(&format!(" {name}=\"{value}\""));
    };
    attribute(
        "fill",
        match &style.fill {
            None => "none".to_owned(),
            Some(paint) => emit_paint(paint),
        },
    );
    attribute("fill-opacity", emit_number(style.fill_opacity));
    attribute(
        "fill-rule",
        match style.fill_rule {
            FillRule::NonZero => "nonzero",
            FillRule::EvenOdd => "evenodd",
        }
        .to_owned(),
    );
    attribute(
        "stroke",
        match &style.stroke {
            None => "none".to_owned(),
            Some(paint) => emit_paint(paint),
        },
    );
    attribute("stroke-width", emit_number(style.stroke_width));
    attribute("stroke-opacity", emit_number(style.stroke_opacity));
    attribute("stroke-linecap", style.line_cap.to_string());
    attribute("stroke-linejoin", style.line_join.to_string());
    attribute("stroke-miterlimit", emit_number(style.miter_limit));
    if !style.stroke_dasharray.is_empty() {
        let values: Vec<String> = style
            .stroke_dasharray
            .iter()
            .map(|d| emit_number(*d))
            .collect();
        attribute("stroke-dasharray", values.join(" "));
        attribute("stroke-dashoffset", emit_number(style.stroke_dashoffset));
    }
    attribute("opacity", emit_number(style.opacity));
    out
}

/// Emit resolved shapes as an SVG document with the given viewport.
///
/// A `view_box` here is a caller decision about the emitted coordinate
/// system — [`crate::svg::emit_svg_document`] deliberately passes `None`,
/// because its shapes are already in final user space.
#[must_use]
pub fn emit_svg(
    shapes: &[SvgShape],
    width: f64,
    height: f64,
    view_box: Option<[f64; 4]>,
) -> String {
    let mut out = emit_svg_header(width, height, view_box);
    for shape in shapes {
        emit_shape(&mut out, shape);
    }
    out.push_str("</svg>\n");
    out
}

/// Emit vector paths and embedded PNGs in their supplied painter order.
///
/// Shape-only input has exactly the same bytes as [`emit_svg`]. Images use
/// self-contained data URIs; no image decoder, filesystem or network access
/// occurs here. Resource and geometry admission belong to the caller.
#[must_use]
pub fn emit_svg_elements(
    elements: &[SvgElement],
    width: f64,
    height: f64,
    view_box: Option<[f64; 4]>,
) -> String {
    let mut out = emit_svg_header(width, height, view_box);
    for element in elements {
        match element {
            SvgElement::Shape(shape) => emit_shape(&mut out, shape),
            SvgElement::Image(image) => emit_image(&mut out, image),
        }
    }
    out.push_str("</svg>\n");
    out
}

fn emit_svg_header(width: f64, height: f64, view_box: Option<[f64; 4]>) -> String {
    let mut out = String::from("<svg xmlns=\"http://www.w3.org/2000/svg\"");
    out.push_str(&format!(
        " width=\"{}\" height=\"{}\"",
        emit_number(width),
        emit_number(height)
    ));
    if let Some([x, y, w, h]) = view_box {
        out.push_str(&format!(
            " viewBox=\"{} {} {} {}\"",
            emit_number(x),
            emit_number(y),
            emit_number(w),
            emit_number(h)
        ));
    }
    out.push_str(">\n");
    out
}

fn emit_shape(out: &mut String, shape: &SvgShape) {
    out.push_str(&format!(
        "<path d=\"{}\"{}/>\n",
        emit_path_data(&shape.path),
        emit_style_attributes(&shape.style)
    ));
}

fn emit_image(out: &mut String, image: &SvgEmbeddedImage) {
    let [a, b, c, d, e, f] = image.transform.map(emit_number);
    let [x, y, width, height] = image.bounds.map(emit_number);
    out.push_str(&format!(
        "<g transform=\"matrix({a} {b} {c} {d} {e} {f})\" opacity=\"{}\">\n\
         <svg x=\"0\" y=\"0\" width=\"1\" height=\"1\" viewBox=\"0 0 1 1\" preserveAspectRatio=\"none\" overflow=\"hidden\">\n\
         <image x=\"{x}\" y=\"{y}\" width=\"{width}\" height=\"{height}\" preserveAspectRatio=\"none\" color-interpolation=\"linearRGB\" href=\"data:image/png;base64,",
        emit_number(image.opacity)
    ));
    emit_base64(out, &image.png);
    out.push_str("\"/>\n</svg>\n</g>\n");
}

fn emit_base64(out: &mut String, bytes: &[u8]) {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        out.push(char::from(DIGITS[usize::from(a >> 2)]));
        out.push(char::from(DIGITS[usize::from((a & 3) << 4 | b >> 4)]));
        out.push(if chunk.len() > 1 {
            char::from(DIGITS[usize::from((b & 15) << 2 | c >> 6)])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(DIGITS[usize::from(c & 63)])
        } else {
            '='
        });
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_cubic_viewport_bound(document: &SvgDocument, controls: [Vec3; 4]) {
        assert_eq!(document.shapes.len(), 1);
        let points = document.shapes[0].path.points();
        assert!(points.iter().flatten().all(|value| value.is_finite()));
        assert!(points.len() >= 5);
        let pieces = (points.len() - 1) / 2;
        let distance = |a: Vec3, b: Vec3| ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt();
        assert!(distance(points[0], controls[0]) < 1e-10);
        assert!(distance(*points.last().unwrap(), controls[3]) < 1e-10);
        for piece in 0..pieces {
            for sample in 0..=32 {
                let u = sample as f64 / 32.0;
                let t = (piece as f64 + u) / pieces as f64;
                let original = crate::bezier::cubic_point(
                    controls[0],
                    controls[1],
                    controls[2],
                    controls[3],
                    t,
                );
                let reduced = crate::bezier::quadratic_point(
                    points[2 * piece],
                    points[2 * piece + 1],
                    points[2 * piece + 2],
                    u,
                );
                assert!(distance(original, reduced) <= DEFAULT_SVG_TOLERANCE);
            }
        }
    }

    #[test]
    fn finite_huge_cubics_import_through_viewbox_minification_and_shear() {
        // All authored coordinates and the viewBox width are finite. The
        // old 3*h arithmetic overflowed before this visible 100px arch existed.
        let path = "M7e307 0 C7e307 1e307 8e307 1e307 8e307 0";
        for (attributes, transform, controls) in [
            (
                "viewBox=\"7e307 0 1e307 1e307\"",
                "",
                [
                    [0.0, 0.0, 0.0],
                    [0.0, 100.0, 0.0],
                    [100.0, 100.0, 0.0],
                    [100.0, 0.0, 0.0],
                ],
            ),
            (
                "",
                "matrix(1e-305 0 0 5e-306 -700 0)",
                [
                    [0.0, 0.0, 0.0],
                    [0.0, 50.0, 0.0],
                    [100.0, 50.0, 0.0],
                    [100.0, 0.0, 0.0],
                ],
            ),
            (
                "",
                "matrix(1e-305 2e-306 3e-306 1e-305 -700 -140)",
                [
                    [0.0, 0.0, 0.0],
                    [30.0, 100.0, 0.0],
                    [130.0, 120.0, 0.0],
                    [100.0, 20.0, 0.0],
                ],
            ),
        ] {
            let source = format!(
                "<svg width=\"100\" height=\"100\" {attributes}><path transform=\"{transform}\" d=\"{path}\"/></svg>"
            );
            let limits = SvgLimits {
                max_path_commands: 2,
                ..SvgLimits::default()
            };
            let document = SvgDocument::parse_with_limits(source.as_bytes(), &limits).unwrap();
            assert_cubic_viewport_bound(&document, controls);
        }
    }

    #[test]
    fn minification_retry_keeps_successful_imports_and_resource_refusals() {
        let data = "M0 0 C0 1000 1000 1000 1000 0";
        let source = format!(
            "<svg width=\"100\" height=\"100\" viewBox=\"0 0 1000 1000\"><path d=\"{data}\"/></svg>"
        );
        let document = SvgDocument::parse(source.as_bytes()).unwrap();
        let prior = parse_path_data(data, 1, &mut 0, 2, 0.05, 65536).unwrap();
        let relaxed = parse_path_data(data, 1, &mut 0, 2, 0.5, 65536).unwrap();
        assert_ne!(
            prior.num_points(),
            relaxed.num_points(),
            "fixture distinguishes unconditional coarsening"
        );
        let expected: Vec<Vec3> = prior
            .points()
            .iter()
            .map(|p| [0.1 * p[0], 0.1 * p[1], 0.0])
            .collect();
        assert_eq!(document.shapes[0].path.points(), expected);

        let huge = b"<svg width=\"100\" height=\"100\" viewBox=\"7e307 0 1e307 1e307\"><path d=\"M7e307 0 C7e307 1e307 8e307 1e307 8e307 0\"/></svg>";
        for (commands, points) in [(1, 65536), (2, 5)] {
            let limits = SvgLimits {
                max_path_commands: commands,
                max_output_points: points,
                ..SvgLimits::default()
            };
            let error = SvgDocument::parse_with_limits(huge, &limits).unwrap_err();
            assert!(matches!(
                error,
                SvgError::TooManyCommands { .. } | SvgError::TooManyPoints { .. }
            ));
        }
    }

    #[test]
    fn minification_retry_requires_a_finite_nonsingular_contracting_map() {
        for affine in [
            Affine {
                a: 1e-305,
                b: 0.0,
                c: 0.0,
                d: 0.0,
                e: 0.0,
                f: 0.0,
            },
            Affine {
                a: 1e-305,
                b: 0.0,
                c: 0.0,
                d: 2.0,
                e: 0.0,
                f: 0.0,
            },
            Affine {
                a: 1e-305,
                b: 2.0,
                c: 0.0,
                d: 1e-305,
                e: 0.0,
                f: 0.0,
            },
        ] {
            assert_eq!(
                affine.minified_tolerance(DEFAULT_SVG_TOLERANCE, 1).unwrap(),
                None
            );
        }
        let source = b"<svg><path transform=\"matrix(1e-305 0 0 0 -700 0)\" d=\"M7e307 0 C7e307 1e307 8e307 1e307 8e307 0\"/></svg>";
        assert!(matches!(
            SvgDocument::parse(source),
            Err(SvgError::Geometry {
                source: GeomError::ToleranceUnreachable { .. }
            })
        ));
        let nonfinite = Affine {
            a: f64::INFINITY,
            ..Affine::IDENTITY
        };
        assert!(matches!(
            nonfinite.minified_tolerance(DEFAULT_SVG_TOLERANCE, 1),
            Err(SvgError::NonFinite { .. })
        ));
    }

    #[test]
    fn embedded_image_base64_matches_known_padding_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            let mut actual = String::new();
            emit_base64(&mut actual, input.as_bytes());
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn named_colors_use_css_values_independent_of_scene_palettes() {
        assert_eq!(named_color("red").unwrap().to_hex(), "#FF0000");
        assert_eq!(named_color("green").unwrap().to_hex(), "#008000");
        assert_eq!(named_color("rebeccapurple").unwrap().to_hex(), "#663399");
    }

    #[test]
    fn named_color_lookup_is_case_insensitive_and_rejects_non_names() {
        assert_eq!(named_color("ReBeCcApUrPlE"), named_color("rebeccapurple"));
        assert_eq!(named_color("DARKGREY"), named_color("darkgray"));
        for name in [
            "unknown-color",
            "none",
            "transparent",
            "currentColor",
            "#abc",
            "rgb(1,2,3)",
        ] {
            assert_eq!(named_color(name), None, "{name}");
        }
    }

    fn parse(text: &str) -> Result<SvgDocument, SvgError> {
        SvgDocument::parse(text.as_bytes())
    }

    /// Fail with a message. ubs bans `panic!`/`unreachable!` and clippy
    /// bans `assert!(false, …)`; a non-constant failing assertion is the
    /// compliant form.
    #[track_caller]
    fn fail(message: String) {
        assert!(message.is_empty(), "{message}");
    }

    // -------------------------------------------------------- unit: values

    #[test]
    fn length_units_resolve_at_96dpi() {
        let line = 1;
        assert_eq!(parse_length("10", line, "t"), Ok(Length::User(10.0)));
        assert_eq!(parse_length("10px", line, "t"), Ok(Length::User(10.0)));
        assert_eq!(parse_length("1in", line, "t"), Ok(Length::User(96.0)));
        assert_eq!(parse_length("72pt", line, "t"), Ok(Length::User(96.0)));
        assert_eq!(parse_length("6pc", line, "t"), Ok(Length::User(96.0)));
        assert_eq!(parse_length("2.54cm", line, "t"), Ok(Length::User(96.0)));
        assert_eq!(parse_length("25.4mm", line, "t"), Ok(Length::User(96.0)));
        assert_eq!(parse_length("50%", line, "t"), Ok(Length::Percent(0.5)));
        assert!(parse_length("1em", line, "t").is_err());
        assert!(parse_length("1q", line, "t").is_err());
        assert!(parse_length("abc", line, "t").is_err());
    }

    #[test]
    fn transform_list_composes_in_document_order() {
        // translate(10 10) scale(2): point (1,1) → scale first → (2,2) → +10.
        let m = parse_transform("translate(10 10) scale(2)", 1).expect("parses");
        assert_eq!(m.apply(1.0, 1.0), (12.0, 12.0));
        // translate(10) alone shifts x only.
        let m = parse_transform("translate(10)", 1).expect("parses");
        assert_eq!(m.apply(1.0, 1.0), (11.0, 1.0));
        // rotate(90 5 5) rotates about (5,5).
        let m = parse_transform("rotate(90 5 5)", 1).expect("parses");
        let (x, y) = m.apply(6.0, 5.0);
        assert!((x - 5.0).abs() < 1e-12 && (y - 6.0).abs() < 1e-12);
        let m = parse_transform("matrix(1 0 0 1 3 4)", 1).expect("parses");
        assert_eq!(m.apply(0.0, 0.0), (3.0, 4.0));
    }

    #[test]
    fn entities_decode_predefined_and_numeric_only() {
        assert_eq!(
            Lexer::decode_entities("a &amp; b &#65; &#x42; &lt;&gt;&quot;&apos;", 1)
                .expect("decodes"),
            "a & b A B <>\"'"
        );
        assert!(matches!(
            Lexer::decode_entities("&bomb;", 1),
            Err(SvgError::UnknownEntity { .. })
        ));
        assert!(Lexer::decode_entities("&amp", 1).is_err());
        assert!(Lexer::decode_entities("&#xD800;", 1).is_err());
    }

    #[test]
    fn viewbox_mapping_defaults_to_xmidymid_meet() {
        let vp = Viewport {
            width: 200.0,
            height: 100.0,
        };
        let m = viewbox_affine(Some([0.0, 0.0, 100.0, 100.0]), vp, None, 1).expect("maps");
        // s = min(2, 1) = 1, tx = (200-100)/2 = 50.
        assert_eq!(m.apply(0.0, 0.0), (50.0, 0.0));
        assert_eq!(m.apply(100.0, 100.0), (150.0, 100.0));
        // none: stretch.
        let m = viewbox_affine(Some([0.0, 0.0, 100.0, 100.0]), vp, Some("none"), 1).expect("maps");
        assert_eq!(m.apply(50.0, 50.0), (100.0, 50.0));
        // slice: s = max.
        let m = viewbox_affine(
            Some([0.0, 0.0, 100.0, 100.0]),
            vp,
            Some("xMinYMin slice"),
            1,
        )
        .expect("maps");
        assert_eq!(m.apply(0.0, 0.0), (0.0, 0.0));
        assert_eq!(m.apply(100.0, 100.0), (200.0, 200.0));
    }

    #[test]
    fn arc_reaches_its_endpoint() {
        let mut commands = 0usize;
        let path = parse_path_data(
            "M0 0 A1 1 0 0 1 3 4",
            1,
            &mut commands,
            1 << 10,
            DEFAULT_SVG_TOLERANCE,
            1 << 20,
        )
        .expect("arc parses");
        let last = path.points().last().copied().expect("nonempty");
        assert!((last[0] - 3.0).abs() < 1e-9 && (last[1] - 4.0).abs() < 1e-9);
        // The arc's midpoint lies on the unit circle x²+y² around its center.
        let mut commands = 0usize;
        let path = parse_path_data(
            "M1 0 A1 1 0 0 1 0 1",
            1,
            &mut commands,
            1 << 10,
            DEFAULT_SVG_TOLERANCE,
            1 << 20,
        )
        .expect("arc parses");
        let n = path.num_points() / 2;
        let mid = path.nth_curve_point(n / 2, 0.5).expect("point");
        let r = (mid[0] * mid[0] + mid[1] * mid[1]).sqrt();
        assert!((r - 1.0).abs() < 0.01, "midpoint radius {r}");
    }

    #[test]
    fn svg_arc_error_is_bounded_against_the_magnified_circle() {
        let tolerance = 0.001;
        let doc = SvgDocument::parse_with_tolerance(
            br#"<svg><g transform="scale(100)"><path d="M10 0 a10 10 0 0 1 -10 10"/></g></svg>"#,
            &SvgLimits::default(),
            tolerance,
        )
        .expect("magnified quarter circle");
        let arc = &doc.shapes[0].path;
        assert_eq!(arc.points().last(), Some(&[0.0, 1000.0, 0.0]));
        for curve in 0..arc.num_curves() {
            for sample in 0..=16 {
                let p = arc
                    .nth_curve_point(curve, f64::from(sample) / 16.0)
                    .unwrap();
                let radius = (p[0] * p[0] + p[1] * p[1]).sqrt();
                assert!((radius - 1000.0).abs() <= tolerance, "{p:?}: r = {radius}");
                assert!(p[0] >= -tolerance && p[1] >= -tolerance);
            }
        }
    }

    #[test]
    fn svg_arc_flags_and_rotated_ellipses_are_independent_of_source_units() {
        // Rotation by 90° places the two cardinal endpoints on y and -x.
        // Each flag pair chooses one of the two possible centers and a sweep.
        for scale in [1e-90_f64, 1.0, 1e90] {
            for (large, sweep) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let data = format!(
                    "M0 {} A{} {scale} 90 {large} {sweep} {} 0",
                    2.0 * scale,
                    2.0 * scale,
                    -scale
                );
                let path = parse_path_data(&data, 1, &mut 0, 2, scale * 0.0001, 4096).unwrap();
                let (cx, cy) = if large == sweep {
                    (-1.0, 2.0)
                } else {
                    (0.0, 0.0)
                };
                let mut length = 0.0;
                let mut previous = (0.0, 2.0);
                let mut signed_area = 0.0;
                for curve in 0..path.num_curves() {
                    for sample in 1..=8 {
                        let p = path
                            .nth_curve_point(curve, f64::from(sample) / 8.0)
                            .unwrap();
                        let (x, y) = (p[0] / scale, p[1] / scale);
                        let radius = ((x - cx).powi(2) + ((y - cy) / 2.0).powi(2)).sqrt();
                        assert!((radius - 1.0).abs() < 0.0001);
                        length += ((x - previous.0).powi(2) + (y - previous.1).powi(2)).sqrt();
                        signed_area += (previous.0 - cx) * (y - cy) - (previous.1 - cy) * (x - cx);
                        previous = (x, y);
                    }
                }
                assert_eq!(length > 4.0, large == 1);
                assert_eq!(signed_area > 0.0, sweep == 1);
                assert_eq!(path.last_point(), Some([-scale, 0.0, 0.0]));
            }
        }
    }

    #[test]
    fn svg_arc_subdivision_respects_the_remaining_document_point_budget() {
        let error = parse_path_data("M1 0 A1 1 0 0 1 0 1", 1, &mut 0, 2, 1e-8, 8)
            .expect_err("eight points cannot meet the circle tolerance");
        assert!(matches!(error, SvgError::TooManyPoints { limit: 8 }));
    }

    #[test]
    fn svg_arc_resolves_exact_and_near_cardinal_diameters_at_tight_tolerance() {
        let tolerance = 0.0001;
        let path = parse_path_data(
            "M1000 0 A1000 1000 0 1 1 -1000 0 A1000 1000 0 1 1 1000 0",
            1,
            &mut 0,
            3,
            tolerance,
            8192,
        )
        .unwrap();
        assert_eq!(path.points().first(), path.points().last());
        for curve in 0..path.num_curves() {
            let [x, y, _] = path.nth_curve_point(curve, 0.5).unwrap();
            assert!(((x * x + y * y).sqrt() - 1000.0).abs() <= tolerance);
        }

        // A quarter-turned ellipse with the same x semi-axis. Its center
        // sits slightly above the chord. Dropping that offset misses the
        // analytic midpoint by more than the entire requested tolerance.
        let d = 1000.0_f64 - 1e-9;
        let data = format!("M-{d} 0 A500 1000 90 0 1 {d} 0");
        let path = parse_path_data(&data, 1, &mut 0, 2, tolerance, 8192).unwrap();
        let expected_y = -500.0 + 0.5 * ((1000.0 - d) * (1000.0 + d)).sqrt();
        let midpoint = path.points()[path.num_curves()];
        assert!(midpoint[0].abs() <= tolerance);
        assert!((midpoint[1] - expected_y).abs() <= tolerance);
    }

    #[test]
    fn tiny_quadratic_handles_stay_authored() {
        for data in ["M0 0Q1e-30 0 1 1", "M0 0q1e-30 0 1 1"] {
            let mut commands = 0usize;
            let path = parse_path_data(
                data,
                1,
                &mut commands,
                1 << 10,
                DEFAULT_SVG_TOLERANCE,
                1 << 20,
            )
            .expect("quadratic parses");
            assert_eq!(
                path.points(),
                &[[0.0, 0.0, 0.0], [1e-30, 0.0, 0.0], [1.0, 1.0, 0.0]],
                "{data}"
            );
        }
    }

    #[test]
    fn relative_and_implicit_commands_parse() {
        let mut commands = 0usize;
        let path = parse_path_data(
            "m10 10 20 0 0 20 z",
            1,
            &mut commands,
            1 << 10,
            DEFAULT_SVG_TOLERANCE,
            1 << 20,
        )
        .expect("parses");
        // m + 2 implicit l + z ⇒ the path closes at (10,10).
        assert!(path.is_closed());
        let first = path.points()[0];
        let last = *path.points().last().expect("nonempty");
        assert!((first[0] - last[0]).abs() < 1e-8 && (first[1] - last[1]).abs() < 1e-8);
    }

    #[test]
    fn smooth_curves_reflect_handles() {
        let mut commands = 0usize;
        // S after C reflects the second control: C handle2 (20,0) about
        // cur (30,0) → (40,0); the S segment must start horizontally.
        let path = parse_path_data(
            "M0 0 C10 0 20 0 30 0 S50 10 60 10",
            1,
            &mut commands,
            1 << 10,
            DEFAULT_SVG_TOLERANCE,
            1 << 20,
        )
        .expect("parses");
        let last = path.points().last().copied().expect("nonempty");
        assert!((last[0] - 60.0).abs() < 1e-9 && (last[1] - 10.0).abs() < 1e-9);
    }

    // --------------------------------------------------- unit: refusal names

    #[test]
    fn doctype_is_refused_by_name() {
        let err = parse("<!DOCTYPE svg><svg/>").expect_err("refused");
        assert!(matches!(err, SvgError::DoctypeRefused { .. }));
        // Case-insensitive, and billion-laughs-style internal subsets are
        // refused before any entity machinery runs.
        let bomb = "<!doctype lolz [<!ENTITY lol \"lol\"><!ENTITY lol2 \"&lol;&lol;\">]>\
                    <svg><!-- nothing --></svg>";
        assert!(matches!(
            parse(bomb).expect_err("refused"),
            SvgError::DoctypeRefused { .. }
        ));
    }

    #[test]
    fn unicode_markup_declarations_are_refused_without_slicing_codepoints() {
        // Exercise the raw parser as well as the public admission facade:
        // byte nine falls inside a multi-byte character in each declaration.
        for declaration in ["<!éééé>", "<!😀😀>", "<!abc界界>"] {
            for (source, expected_line) in [
                (format!("{declaration}<svg/>"), 1),
                (format!("<svg>\n{declaration}</svg>"), 2),
            ] {
                for result in [
                    parse(&source).map(|_| ()),
                    crate::SvgDocument::parse(source.as_bytes()).map(|_| ()),
                ] {
                    assert!(
                        matches!(result, Err(SvgError::Malformed { line, .. }) if line == expected_line),
                        "unsupported declaration must return a named error: {source:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn external_refs_are_refused_wherever_they_appear() {
        for doc in [
            "<svg><use href=\"http://evil.example/x.svg#y\"/></svg>",
            "<svg><use xlink:href=\"file:///etc/passwd\"/></svg>",
            "<svg><a href=\"https://example.com\"><rect width=\"1\" height=\"1\"/></a></svg>",
            "<svg><rect width=\"1\" height=\"1\" fill=\"url(http://evil.example/g.svg#g)\"/></svg>",
            "<svg><rect width=\"1\" height=\"1\" clip-path=\"url(http://evil.example/c.svg#c)\"/></svg>",
        ] {
            assert!(
                matches!(parse(doc), Err(SvgError::ExternalRef { .. })),
                "{doc} must refuse its external reference"
            );
        }
    }

    #[test]
    fn reject_matrix_names_the_four_headline_features() {
        let cases = [
            (
                "<svg><rect width=\"1\" height=\"1\" mask=\"url(#m)\"/></svg>",
                "mask",
            ),
            (
                "<svg><defs><linearGradient id=\"g\"/></defs><rect width=\"1\" height=\"1\" fill=\"url(#g)\"/></svg>",
                "gradient",
            ),
            (
                "<svg><defs><pattern id=\"p\"/></defs><rect width=\"1\" height=\"1\" fill=\"url(#p)\"/></svg>",
                "pattern",
            ),
            (
                "<svg><rect width=\"1\" height=\"1\" filter=\"url(#f)\"/></svg>",
                "filter",
            ),
        ];
        for (doc, feature) in cases {
            match parse(doc) {
                Err(SvgError::UnsupportedFeature { feature: f, .. }) => {
                    assert_eq!(f, feature, "{doc}");
                }
                other => fail(format!(
                    "{doc}: expected UnsupportedFeature({feature}), got {other:?}"
                )),
            }
        }
        // The elements themselves are rejected when encountered.
        for (doc, feature) in [
            ("<svg><text>hi</text></svg>", "text"),
            ("<svg><image href=\"#x\"/></svg>", "image"),
            ("<svg><script>alert(1)</script></svg>", "script"),
            ("<svg><foreignObject/></svg>", "foreignObject"),
            ("<svg><animate attributeName=\"x\"/></svg>", "animate"),
            ("<svg><madeup/></svg>", "madeup"),
        ] {
            match parse(doc) {
                Err(SvgError::UnsupportedFeature { feature: f, .. }) => {
                    assert_eq!(f, feature, "{doc}");
                }
                other => fail(format!(
                    "{doc}: expected UnsupportedFeature({feature}), got {other:?}"
                )),
            }
        }
    }

    #[test]
    fn budgets_refuse_by_name() {
        // Depth: 40 nested groups over the default 32.
        let mut deep = String::from("<svg>");
        for _ in 0..40 {
            deep.push_str("<g>");
        }
        assert!(matches!(
            parse(&deep).expect_err("too deep"),
            SvgError::TooDeep { .. }
        ));
        // Tight custom limits refuse fast.
        let limits = SvgLimits {
            max_bytes: 10,
            ..SvgLimits::default()
        };
        assert!(matches!(
            SvgDocument::parse_with_limits(b"<svg></svg>", &limits),
            Err(SvgError::TooLarge { .. })
        ));
        let limits = SvgLimits {
            max_path_commands: 3,
            ..SvgLimits::default()
        };
        assert!(matches!(
            SvgDocument::parse_with_limits(
                b"<svg><path d=\"M0 0L1 1L2 2L3 3L4 4\"/></svg>",
                &limits
            ),
            Err(SvgError::TooManyCommands { .. })
        ));
        let limits = SvgLimits {
            max_use_expansions: 1,
            ..SvgLimits::default()
        };
        let chained = "<svg><defs><g id=\"a\"><use href=\"#b\"/></g>\
                       <g id=\"b\"><use href=\"#c\"/></g><g id=\"c\"><rect width=\"1\" height=\"1\"/></g></defs>\
                       <use href=\"#a\"/></svg>";
        assert!(matches!(
            SvgDocument::parse_with_limits(chained.as_bytes(), &limits),
            Err(SvgError::TooManyUseExpansions { .. })
        ));
    }

    #[test]
    fn use_cycles_and_missing_refs_are_named() {
        let cyc = "<svg><defs><g id=\"a\"><use href=\"#a\"/></g></defs><use href=\"#a\"/></svg>";
        assert_eq!(
            parse(cyc).expect_err("cycle"),
            SvgError::Cycle { id: "a".to_owned() }
        );
        let indirect = "<svg><defs><g id=\"a\"><use href=\"#b\"/></g><g id=\"b\"><use href=\"#a\"/></g></defs><use href=\"#a\"/></svg>";
        assert!(matches!(
            parse(indirect).expect_err("cycle"),
            SvgError::Cycle { .. }
        ));
        let missing = "<svg><use href=\"#nope\"/></svg>";
        assert!(matches!(
            parse(missing).expect_err("missing"),
            SvgError::MissingReference { .. }
        ));
    }

    #[test]
    fn non_finite_values_are_refused_by_name() {
        for doc in [
            "<svg width=\"nan\"/>",
            "<svg><rect width=\"inf\" height=\"1\"/></svg>",
            "<svg><path d=\"M0 0 L1e999 0\"/></svg>",
            "<svg><circle cx=\"0\" cy=\"0\" r=\"1\" stroke-width=\"nan\"/></svg>",
        ] {
            assert!(
                matches!(parse(doc), Err(SvgError::NonFinite { .. })),
                "{doc} must refuse non-finite values"
            );
        }
    }

    #[test]
    fn malformed_xml_is_named_with_a_line() {
        match parse("<svg>\n<rect width=\"1\"></svg>").expect_err("mismatched") {
            SvgError::Malformed { line, .. } => assert_eq!(line, 2),
            other => fail(format!("expected Malformed at line 2, got {other:?}")),
        }
        assert!(matches!(parse(""), Err(SvgError::Malformed { .. })));
        assert!(matches!(parse("<html/>"), Err(SvgError::Malformed { .. })));
        assert!(matches!(
            parse("<svg><rect width=1/></svg>"),
            Err(SvgError::Malformed { .. })
        ));
    }

    // -------------------------------------------- in-module never-panics fuzz

    /// A tiny deterministic PRNG (xorshift64) for the in-module fuzz test.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// Structure-aware never-panics fuzzing (2_000 cases, §16.5): mutate
    /// seed documents with grammar-biased and raw mutations, parse under
    /// tight budgets, and assert every accepted document is finite and
    /// every refusal is typed. Bounded by construction — the budgets refuse
    /// long before any allocation grows.
    #[test]
    fn never_panics_on_mutation_fuzz() {
        const TOKENS: &[&str] = &[
            "<svg>",
            "</svg>",
            "<g>",
            "</g>",
            "<defs>",
            "<use href=\"#a\"/>",
            "<rect width=\"1\" height=\"1\"/>",
            "<path d=\"M0 0L1 1\"/>",
            "<path d=\"M0 0 A1 1 0 0 1 2 2\"/>",
            "transform=\"rotate(45)\"",
            "fill=\"url(#g)\"",
            "fill=\"red\"",
            "style=\"fill:blue;opacity:0.5\"",
            "<!DOCTYPE svg>",
            "<!éééé>",
            "<!😀😀>",
            "&amp;",
            "&bomb;",
            "xlink:href",
            "http://x",
            "M",
            "L",
            "A",
            "Z",
            "1e999",
            "nan",
            "-",
            ".",
            "999999",
            "<circle cx=\"1\" cy=\"2\" r=\"3\"/>",
            "viewBox=\"0 0 10 10\"",
            "preserveAspectRatio=\"none\"",
            "<ellipse rx=\"1\" ry=\"2\"/>",
            "<marker id=\"m\" markerUnits=\"userSpaceOnUse\">",
            "marker-start=\"url(#m)\"",
            "marker-end=\"url(#m)\"",
            "fill=\"context-stroke\"",
            "<clipPath id=\"c\">",
            "clip-path=\"url(#c)\"",
            "clip-rule=\"evenodd\"",
        ];
        const SEEDS: &[&[u8]] = &[
            b"<svg width=\"10\" height=\"10\"><rect width=\"5\" height=\"5\"/></svg>",
            b"<svg viewBox=\"0 0 100 100\"><g transform=\"translate(10,20) scale(2)\">\
              <circle cx=\"50\" cy=\"50\" r=\"20\"/></g></svg>",
            b"<svg><defs><g id=\"a\"><rect width=\"1\" height=\"1\"/></g></defs>\
              <use href=\"#a\" x=\"5\"/></svg>",
            b"<svg><path d=\"M0 0 C1 2 3 4 5 6 S7 8 9 10 Q11 12 13 14 T15 16 \
              A1 1 0 0 1 20 20 Z\"/></svg>",
            b"<svg><rect width=\"1\" height=\"1\" style=\"fill:#ff0000;stroke:blue;\
              stroke-width:2;stroke-dasharray:3 1;fill-rule:evenodd\"/></svg>",
            b"<svg><defs><marker id=\"m\" markerUnits=\"userSpaceOnUse\">\
              <path fill=\"context-stroke\" d=\"M-1 0L4 0L0 1Z\"/></marker></defs>\
              <path stroke=\"red\" marker-end=\"url(#m)\" d=\"M0 0L10 0\"/></svg>",
            b"<svg><defs><clipPath id=\"c\"><rect width=\"3\" height=\"3\"/>\
              </clipPath></defs><g clip-path=\"url(#c)\"><path fill-rule=\"evenodd\"\
              d=\"M-1 -1H5V5H-1Z M1 1H2V2H1Z\"/></g></svg>",
        ];
        let limits = SvgLimits {
            max_bytes: 1 << 16,
            max_depth: 12,
            max_path_commands: 1 << 10,
            max_output_points: 1 << 16,
            max_use_expansions: 64,
            max_elements: 1 << 10,
            max_css_rules: 128,
            max_css_match_work: 1 << 16,
            clip_limits: crate::BooleanLimits {
                max_flattened_segments: 1 << 10,
                max_pair_tests: 1 << 16,
                max_intersections: 1 << 10,
                max_classification_tests: 1 << 17,
                max_output_segments: 1 << 10,
            },
        };
        let mut rng = Rng(0x666d_366e_6d5f_6675);
        for case in 0..2000u64 {
            let mut input = SEEDS[(case as usize) % SEEDS.len()].to_vec();
            let mutations = 1 + rng.below(8);
            for _ in 0..mutations {
                match rng.below(6) {
                    0 => {
                        // Grammar token splice.
                        if !input.is_empty() {
                            let piece = TOKENS[rng.below(TOKENS.len() as u64) as usize];
                            let at = rng.below(input.len() as u64 + 1) as usize;
                            let room = (limits.max_bytes).saturating_sub(input.len());
                            let take = piece.len().min(room);
                            input.splice(at..at, piece[..take].bytes());
                        }
                    }
                    1 => {
                        // Byte flip.
                        if !input.is_empty() {
                            let at = rng.below(input.len() as u64) as usize;
                            input[at] ^= 1 << (rng.below(8) as u32);
                        }
                    }
                    2 => {
                        // Truncate.
                        if !input.is_empty() {
                            input.truncate(rng.below(input.len() as u64 + 1) as usize);
                        }
                    }
                    3 => {
                        // Digit perturbation.
                        let digits: Vec<usize> = input
                            .iter()
                            .enumerate()
                            .filter(|(_, b)| b.is_ascii_digit())
                            .map(|(i, _)| i)
                            .collect();
                        if !digits.is_empty() {
                            let at = digits[rng.below(digits.len() as u64) as usize];
                            input[at] = b'0' + (rng.below(10) as u8);
                        }
                    }
                    4 => {
                        // Duplicate a chunk (budget-bomb steering).
                        if !input.is_empty() {
                            let start = rng.below(input.len() as u64) as usize;
                            let len = (rng.below(64) as usize).min(input.len() - start);
                            let chunk: Vec<u8> = input[start..start + len].to_vec();
                            let at = rng.below(input.len() as u64 + 1) as usize;
                            let room = (limits.max_bytes).saturating_sub(input.len());
                            input.splice(at..at, chunk.into_iter().take(room));
                        }
                    }
                    _ => {
                        // Overwrite with a random byte.
                        if !input.is_empty() {
                            let at = rng.below(input.len() as u64) as usize;
                            input[at] = rng.next() as u8;
                        }
                    }
                }
            }
            // The contract: Ok or a typed Err — never a panic, never a hang
            // (budgets bound the work by construction).
            if let Ok(doc) = SvgDocument::parse_with_limits(&input, &limits) {
                assert!(doc.width.is_finite() && doc.height.is_finite());
                for shape in &doc.shapes {
                    assert!(shape.style.opacity.is_finite());
                    assert!(shape.style.stroke_width.is_finite());
                    for p in shape.path.points() {
                        assert!(
                            p[0].is_finite() && p[1].is_finite() && p[2] == 0.0,
                            "case {case}: non-finite point {p:?}"
                        );
                    }
                }
            }
        }
    }
}
