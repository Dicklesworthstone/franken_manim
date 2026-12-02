//! The Scribe bridge, math half (fm-p5d): a [`fmn_tex::Typeset`]
//! becomes a [`VMobject`] family — **one child per `Sub`** — with the
//! span map intact.
//!
//! The contract (§11.3–11.5): child `i` is `typeset.subs[i]`, so the
//! ordinals [`Typeset::occurrences`] returns are the family's child
//! indices — `isolate=`, `tex_to_color_map`, and
//! `TransformMatchingTex` consume them by source identity, and the
//! Reference's render-twice-and-align hack stays dead. Resolving a
//! whole layout through `fmd_math::paths::resolve_paths` would flatten
//! the per-`Sub` grouping, so each primitive resolves on its own via
//! [`TexEngine::resolve_prim`]: glyphs through the engine's pinned
//! size/upm transform, rules as rectangles, drawn paths (extensible
//! delimiters, radicals, stretchy bands) positioned already.
//!
//! Style follows the Reference's tex mobject — the same defaults as
//! text ([`text_style`]): `stroke_width=0`, `fill_opacity=1.0`,
//! `fill_border_width=0.5`, color WHITE. Scale is calibrated the
//! Reference's way (`tex_mobject.py::get_tex_mob_scale_factor`):
//! typeset a reference "0" and scale so its height is
//! `font_size / font_size_for_unit_height` manim units.

use std::collections::HashSet;
use std::sync::Arc;

use fmn_anim::AnimError;

use fmn_core::color::Srgb;
use fmn_core::types::Vec3;
use fmn_geom::QuadPath;
use fmn_mobject::{CopyMap, IdBuildHasher, Mob, Mobject, Placement, Stage, StageError};
pub use fmn_tex::LineAlign;
use fmn_tex::{Mode, PathContour, PathSeg, Prim, Style as MathStyle, TexEngine, TexError, Typeset};
use fmn_text::FontBook;

use crate::numbers::{DecimalNumber, DecimalValue};
use crate::spans::{SpanKindU8, SpanMapData, SpanMapEntry};
use crate::style::Style;
use crate::text::{
    DEFAULT_FONT_SIZE, DEFAULT_FONT_SIZE_FOR_UNIT_HEIGHT, TextMobjectError, text_style,
};
use crate::vmobject::VMobject;

/// A tex-bridge failure: fmd-math's precise, tier-tagged construct
/// errors pass through untouched (never a blank render); the bridge
/// itself names constructor validation, calibration and contour failures.
#[derive(Debug)]
pub enum TexMobjectError {
    /// A native constructor parameter cannot describe finite geometry.
    InvalidParameter {
        /// The constructor setting that was refused.
        name: &'static str,
        /// The constraint the setting must satisfy.
        reason: &'static str,
    },
    /// The fmn-tex pipeline's precise error, verbatim.
    Tex(TexError),
    /// The calibration probe found no measurable "0" — the math face
    /// roster maps no digit zero (build corruption).
    Calibration,
    /// A contour could not be committed to a [`QuadPath`] — unreachable
    /// in practice (a subpath always starts before any segment is
    /// appended).
    Geometry {
        /// The geometry kernel's report.
        what: String,
    },
}

impl core::fmt::Display for TexMobjectError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidParameter { name, reason } => {
                write!(f, "invalid TeX {name}: {reason}")
            }
            Self::Tex(e) => e.fmt(f),
            Self::Calibration => write!(
                f,
                "the math face roster maps no measurable \"0\" glyph; \
                 tex scale calibration is impossible"
            ),
            Self::Geometry { what } => write!(f, "math contour commit failed: {what}"),
        }
    }
}

impl std::error::Error for TexMobjectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Tex(e) => Some(e),
            _ => None,
        }
    }
}

impl From<TexError> for TexMobjectError {
    fn from(e: TexError) -> Self {
        Self::Tex(e)
    }
}

/// A built tex mobject: the [`VMobject`] family plus the typeset that
/// produced it — the span map `isolate=` / `tex_to_color_map` /
/// `TransformMatchingTex` consume (§11.3).
#[derive(Debug, Clone)]
pub struct TexMobject {
    /// The family: child `i` is `typeset.subs[i]` — one child per glyph,
    /// per rule, per drawn path, in emission order.
    pub vmob: VMobject,
    /// The typeset: the source, the layout, and the submobject table,
    /// intact.
    pub typeset: Typeset,
}

impl TexMobject {
    /// The `isolate=` surface: the child ordinals selected by each
    /// occurrence of `needle` in the source, by source identity.
    #[must_use]
    pub fn occurrences(&self, needle: &str) -> Vec<Vec<usize>> {
        self.typeset.occurrences(needle)
    }

    /// The number of submobjects (`len(Tex(...))`).
    #[must_use]
    pub fn len(&self) -> usize {
        self.typeset.subs.len()
    }

    /// True when the typeset produced no primitives.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The native span map: one entry per `Sub`, in child order — entry
    /// `i` is child ordinal `i`'s source byte range and construct kind.
    /// This is the data the composition root binds into the Studio
    /// inspector's `SpanRegistry` (§11.4).
    #[must_use]
    pub fn span_map(&self) -> SpanMapData {
        let entries = self
            .typeset
            .subs
            .iter()
            .map(|sub| SpanMapEntry {
                start: sub.span.start,
                end: sub.span.end,
                kind: match sub.prim {
                    Prim::Glyph(_) => SpanKindU8::MathGlyph,
                    Prim::Rule(_) => SpanKindU8::MathRule,
                    Prim::Path(_) => SpanKindU8::MathPath,
                },
            })
            .collect();
        SpanMapData {
            source: Arc::from(self.typeset.source.as_str()),
            entries,
        }
    }
}

/// Completing construction as the Reference's `SVGMobject` does
/// (`move_into_position` with `should_center`): a `Tex`/`TexText` added to a
/// stage stands centred on the origin. [`TexMobject::vmob`] itself stays in
/// layout coordinates for builders that compose typeset pieces.
impl From<TexMobject> for Mobject {
    fn from(t: TexMobject) -> Self {
        t.vmob.moved_to([0.0; 3]).into()
    }
}

/// Maximum native parts retained by one adopted TeX binding.
pub const MAX_TEX_BINDING_PARTS: usize = 65_536;
/// Maximum source bytes inspected or retained by one live TeX binding.
pub const MAX_TEX_BINDING_SOURCE_BYTES: usize = 1_048_576;
/// Maximum numeric occurrences replaced in one atomic formula edit.
pub const MAX_TEX_NUMBER_REPLACEMENTS: usize = 4096;
/// Maximum source and replacement point records examined in one formula edit.
pub const MAX_TEX_BINDING_POINTS: usize = 1_048_576;

const DECIMAL_SOURCE_SLOT: &str = r"\decimalmob";

/// A native formula could not be bound or edited. Layout, source ownership,
/// numeric formatting, and placement are checked before publishing children.
#[derive(Debug)]
pub enum TexBindingError {
    /// An arena or paint-record operation failed.
    Animation(AnimError),
    /// The requested decimal formatting or glyph layout failed.
    Number(TextMobjectError),
    /// An entry is not a nonempty UTF-8 range in the current source.
    InvalidSpan {
        /// The native primitive's span ordinal.
        index: usize,
    },
    /// The adopted formula no longer has the bound direct-child layout.
    InvalidLayout {
        /// The violated provenance contract.
        reason: &'static str,
    },
    /// A selected literal does not parse as a finite real number.
    InvalidNumber {
        /// The requested source literal.
        literal: String,
    },
    /// A particular zero-based occurrence does not exist.
    MissingOccurrence {
        /// The requested occurrence.
        index: usize,
        /// Number of literal occurrences in the current source.
        count: usize,
    },
    /// Replacing the requested source would divide or duplicate native ink.
    AmbiguousSelection {
        /// Why this occurrence cannot own an independent numeric slot.
        reason: &'static str,
    },
    /// A fit is empty, degenerate, or cannot retain finite native coordinates.
    InvalidGeometry {
        /// The invalid coordinate or fit.
        reason: &'static str,
    },
    /// A formula edit exceeded a fixed work or storage ceiling.
    BudgetExceeded {
        /// The bounded resource.
        resource: &'static str,
        /// Its ceiling.
        limit: usize,
    },
}

impl TexBindingError {
    /// Whether this refusal represents a native work, storage, or allocation
    /// limit, including the decimal model's own formatting limits.
    #[must_use]
    pub const fn is_budget_exceeded(&self) -> bool {
        matches!(
            self,
            Self::BudgetExceeded { .. }
                | Self::Number(
                    TextMobjectError::ResourceLimit { .. }
                        | TextMobjectError::CapacityOverflow { .. }
                        | TextMobjectError::AllocationFailed { .. }
                )
        )
    }
}

impl core::fmt::Display for TexBindingError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Animation(error) => error.fmt(f),
            Self::Number(error) => error.fmt(f),
            Self::InvalidSpan { index } => {
                write!(f, "TeX span {index} is not a nonempty UTF-8 range")
            }
            Self::InvalidLayout { reason } => write!(f, "adopted TeX layout is invalid: {reason}"),
            Self::InvalidNumber { literal } => {
                write!(f, "TeX literal {literal:?} is not a finite number")
            }
            Self::MissingOccurrence { index, count } => {
                write!(
                    f,
                    "TeX occurrence {index} does not exist ({count} available)"
                )
            }
            Self::AmbiguousSelection { reason } => {
                write!(f, "TeX number selection is ambiguous: {reason}")
            }
            Self::InvalidGeometry { reason } => {
                write!(f, "TeX number placement is invalid: {reason}")
            }
            Self::BudgetExceeded { resource, limit } => {
                write!(f, "live TeX exceeds the {limit} {resource} budget")
            }
        }
    }
}

impl std::error::Error for TexBindingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Animation(error) => Some(error),
            Self::Number(error) => Some(error),
            _ => None,
        }
    }
}

impl From<AnimError> for TexBindingError {
    fn from(error: AnimError) -> Self {
        Self::Animation(error)
    }
}

impl From<StageError> for TexBindingError {
    fn from(error: StageError) -> Self {
        Self::Animation(AnimError::Stage(error))
    }
}

impl From<TextMobjectError> for TexBindingError {
    fn from(error: TextMobjectError) -> Self {
        Self::Number(error)
    }
}

/// The installed numeric root and its initial formatting model. Move these
/// into the ordinary native numeric animations, such as
/// [change_decimal_to_value](crate::numbers::change_decimal_to_value).
/// The handle remains stable as its numeric glyph children regenerate.
#[derive(Debug, Clone)]
pub struct TexNumberBinding<T: DecimalValue = f64> {
    mob: Mob,
    decimal: DecimalNumber<T>,
}

impl<T: DecimalValue> TexNumberBinding<T> {
    /// The numeric root actually installed in the formula.
    #[must_use]
    pub fn mobject(&self) -> Mob {
        self.mob
    }

    /// The initial value and formatting configuration of the installed number.
    /// Subsequent animations own their own model; this is not a live readback.
    #[must_use]
    pub fn decimal(&self) -> &DecimalNumber<T> {
        &self.decimal
    }

    /// Consume the binding into the handle and model accepted by native
    /// ChangingDecimal, ChangeDecimalToValue, and CountInFrom helpers.
    #[must_use]
    pub fn into_parts(self) -> (Mob, DecimalNumber<T>) {
        (self.mob, self.decimal)
    }
}

/// Source provenance for an adopted flat TeX formula, with explicit live
/// numeric slots. Unselected primitive handles and painter order survive
/// replacement; selected source is rewritten to an opaque decimal slot.
///
/// This binding retains the formula's direct-child identities, not the
/// replaceable descendants inside a number. Thus numeric animations can
/// regenerate glyphs while later selections and newly planned
/// [matching animations](crate::text_matching::TransformMatchingTex::from_bindings)
/// remain valid. A matching plan separately freezes the current descendant
/// topology and refuses a regeneration between planning and begin.
///
/// Cloning this value refers to the same formula. Use [Self::for_copy] with
/// the arena's explicit copy map to bind a copied family. Restoring an older
/// arena snapshot also requires the corresponding older binding.
#[derive(Debug, Clone)]
pub struct TexSpanBinding {
    root: Mob,
    spans: SpanMapData,
    children: Vec<Mob>,
    numeric_slots: Vec<Mob>,
}

/// Per selected occurrence, the span-map entries it owns; per native child,
/// the occurrence that owns it.
type SelectedParts = (Vec<Vec<usize>>, Vec<Option<usize>>);

impl TexSpanBinding {
    /// Bind a native map saved before adopting a Tex or TexText value. Entry
    /// i must still describe direct child i; mapped primitives must be leaves.
    ///
    /// # Errors
    /// Stale handles, invalid UTF-8 spans, regrouped primitives, or budgets.
    pub fn new(stage: &Stage, root: Mob, spans: SpanMapData) -> Result<Self, TexBindingError> {
        let entry = stage.get(root).ok_or(AnimError::StaleHandle(root))?;
        tex_budget(
            entry.submobjects().len(),
            MAX_TEX_BINDING_PARTS,
            "parts per formula",
        )?;
        let binding = Self {
            root,
            spans,
            children: entry.submobjects().to_vec(),
            numeric_slots: Vec::new(),
        };
        binding.validate(stage)?;
        Ok(binding)
    }

    /// The bound formula root.
    #[must_use]
    pub fn mobject(&self) -> Mob {
        self.root
    }

    /// Current source and native direct-child spans. Numeric entries identify
    /// whole live slots, not their transient digit descendants. Pass this
    /// binding itself to the explicit grouped matching constructor.
    #[must_use]
    pub fn span_map(&self) -> &SpanMapData {
        &self.spans
    }

    /// Complete native primitives in each literal occurrence, in source
    /// occurrence order and original emission order within each occurrence.
    ///
    /// # Errors
    /// The bound direct-child layout is stale or the query exceeds its budget.
    pub fn occurrences(
        &self,
        stage: &Stage,
        literal: &str,
    ) -> Result<Vec<Vec<Mob>>, TexBindingError> {
        self.validate(stage)?;
        let ranges = self.literal_ranges(literal)?;
        let mut groups = vec![Vec::new(); ranges.len()];
        for (index, span) in self.spans.entries.iter().enumerate() {
            if let Some(occurrence) = ranges
                .partition_point(|&(start, _)| start <= span.start)
                .checked_sub(1)
                && span.end <= ranges[occurrence].1
            {
                groups[occurrence].push(self.children[index]);
            }
        }
        Ok(groups)
    }

    /// Bind a copied formula using every retained handle's explicit remapping.
    /// Missing mappings are refused, including a map for a different family.
    ///
    /// # Errors
    /// Incomplete copy map, stale destination, or changed copied topology.
    pub fn for_copy(&self, stage: &Stage, copied: &CopyMap) -> Result<Self, TexBindingError> {
        let remap = |mob| {
            copied.get(mob).ok_or(TexBindingError::InvalidLayout {
                reason: "the copy map does not cover every bound formula handle",
            })
        };
        let binding = Self {
            root: remap(self.root)?,
            spans: self.spans.clone(),
            children: self
                .children
                .iter()
                .map(|&mob| remap(mob))
                .collect::<Result<_, _>>()?,
            numeric_slots: self
                .numeric_slots
                .iter()
                .map(|&mob| remap(mob))
                .collect::<Result<_, _>>()?,
        };
        binding.validate(stage)?;
        Ok(binding)
    }

    /// Replace one zero-based source occurrence with an independently animated
    /// decimal and return that actual installed root (C-20). The supplied
    /// decimal is a formatting template; its initial value comes from literal.
    /// The first selected glyph supplies root and digit paint (C-21).
    ///
    /// The number fits the selected run's width and center. A common staged
    /// affine placement is retained, including rotation and nonuniform scale;
    /// individually transformed primitives instead use their world bounds.
    /// The fit lives on the numeric root and every current descendant, so the
    /// first numeric animation sample retains that placement.
    ///
    /// # Errors
    /// All source, formatting, ownership and finite-coordinate checks happen
    /// before any adopted graph changes.
    pub fn make_number_changeable(
        &mut self,
        stage: &mut Stage,
        literal: &str,
        index: usize,
        format: DecimalNumber,
        book: &FontBook,
    ) -> Result<TexNumberBinding, TexBindingError> {
        let mut numbers = self.replace_numbers(stage, literal, Some(index), format, book)?;
        Ok(numbers.remove(0))
    }

    /// Replace every occurrence atomically, returning independent installed
    /// numbers in source order. A missing valid literal returns an empty list.
    ///
    /// # Errors
    /// As [Self::make_number_changeable]. Every replacement is prepared before
    /// the first arena allocation; a rejected occurrence leaves all unchanged.
    pub fn make_numbers_changeable(
        &mut self,
        stage: &mut Stage,
        literal: &str,
        format: DecimalNumber,
        book: &FontBook,
    ) -> Result<Vec<TexNumberBinding>, TexBindingError> {
        self.replace_numbers(stage, literal, None, format, book)
    }

    /// Replace one source occurrence with an explicitly valued readout.
    ///
    /// Unlike [Self::make_number_changeable], `literal` selects source ink;
    /// it is not parsed as a number. The supplied decimal owns both its
    /// initial value and formatting, so a symbol such as `z` can become a
    /// complex readout built with `DecimalNumber::new((1.0, 2.0))`.
    /// The installed root retains the selection's paint and affine placement
    /// and can be passed directly to the native numeric animations.
    ///
    /// # Errors
    /// As [Self::make_number_changeable]. A selection must own complete,
    /// unambiguous native ink; no live graph changes occur on a refused value,
    /// layout, or selection.
    pub fn make_value_changeable<T: DecimalValue>(
        &mut self,
        stage: &mut Stage,
        literal: &str,
        index: usize,
        decimal: DecimalNumber<T>,
        book: &FontBook,
    ) -> Result<TexNumberBinding<T>, TexBindingError> {
        let value = decimal.value();
        let mut numbers =
            self.replace_values(stage, literal, Some(index), (decimal, value), book)?;
        Ok(numbers.remove(0))
    }

    /// Replace all source occurrences with independent, explicitly valued
    /// readouts, in source order. The decimal may carry a real or complex
    /// value. A missing selection returns an empty list.
    ///
    /// # Errors
    /// As [Self::make_value_changeable]. Every replacement is validated and
    /// prepared before the first live graph edit.
    pub fn make_values_changeable<T: DecimalValue>(
        &mut self,
        stage: &mut Stage,
        literal: &str,
        decimal: DecimalNumber<T>,
        book: &FontBook,
    ) -> Result<Vec<TexNumberBinding<T>>, TexBindingError> {
        let value = decimal.value();
        self.replace_values(stage, literal, None, (decimal, value), book)
    }

    pub(crate) fn numeric_slots(&self) -> &[Mob] {
        &self.numeric_slots
    }

    pub(crate) fn validate(&self, stage: &Stage) -> Result<(), TexBindingError> {
        tex_budget(
            self.spans.source.len(),
            MAX_TEX_BINDING_SOURCE_BYTES,
            "source bytes",
        )?;
        tex_budget(
            self.children.len(),
            MAX_TEX_BINDING_PARTS,
            "parts per formula",
        )?;
        let entry = stage
            .get(self.root)
            .ok_or(AnimError::StaleHandle(self.root))?;
        let invalid = |reason| TexBindingError::InvalidLayout { reason };
        if !entry.buffer.is_empty() || entry.submobjects() != self.children.as_slice() {
            return Err(invalid(
                "the formula must retain its point-free root and direct-child order",
            ));
        }
        if self.spans.entries.len() > self.children.len() {
            return Err(invalid("there are more source spans than direct children"));
        }
        let slots: HashSet<Mob, IdBuildHasher> = self.numeric_slots.iter().copied().collect();
        let unique: HashSet<Mob, IdBuildHasher> = self.children.iter().copied().collect();
        if unique.len() != self.children.len() {
            return Err(invalid("a native child appears more than once"));
        }
        if slots.len() != self.numeric_slots.len() || slots.iter().any(|mob| !unique.contains(mob))
        {
            return Err(invalid("a numeric slot no longer belongs to the formula"));
        }
        for (index, &child) in self.children.iter().enumerate() {
            let part = stage.get(child).ok_or(AnimError::StaleHandle(child))?;
            if self.spans.entries.is_empty() && !part.buffer.is_empty() {
                return Err(invalid(
                    "point-bearing formula primitives require a native source map",
                ));
            }
            if slots.contains(&child) {
                if !part.buffer.is_empty()
                    || self
                        .spans
                        .entries
                        .get(index)
                        .and_then(|span| self.spans.source.get(span.start..span.end))
                        != Some(DECIMAL_SOURCE_SLOT)
                {
                    return Err(invalid(
                        "a live number must retain its point-free source slot",
                    ));
                }
            } else if !part.submobjects().is_empty() {
                return Err(invalid(
                    "a native primitive was regrouped outside a live number slot",
                ));
            }
        }
        for (index, span) in self.spans.entries.iter().enumerate() {
            if self
                .spans
                .source
                .get(span.start..span.end)
                .is_none_or(str::is_empty)
            {
                return Err(TexBindingError::InvalidSpan { index });
            }
        }
        Ok(())
    }

    fn literal_ranges(&self, literal: &str) -> Result<Vec<(usize, usize)>, TexBindingError> {
        tex_budget(literal.len(), MAX_TEX_BINDING_SOURCE_BYTES, "query bytes")?;
        let mut ranges = Vec::new();
        if !literal.is_empty() {
            for (start, matched) in self.spans.source.match_indices(literal) {
                tex_budget(
                    ranges.len() + 1,
                    MAX_TEX_NUMBER_REPLACEMENTS,
                    "literal occurrences",
                )?;
                ranges.push((start, start + matched.len()));
            }
        }
        Ok(ranges)
    }

    fn selected_parts(&self, ranges: &[(usize, usize)]) -> Result<SelectedParts, TexBindingError> {
        let mut groups = vec![Vec::new(); ranges.len()];
        let mut owners = vec![None; self.children.len()];
        let mut seen_spans = vec![std::collections::BTreeSet::new(); ranges.len()];
        for (index, span) in self.spans.entries.iter().enumerate() {
            let first = ranges.partition_point(|&(_, end)| end <= span.start);
            let after = ranges.partition_point(|&(start, _)| start < span.end);
            if first == after {
                continue;
            }
            let (start, end) = ranges[first];
            if first + 1 == after && start <= span.start && span.end <= end {
                if !seen_spans[first].insert((span.start, span.end)) {
                    return Err(TexBindingError::AmbiguousSelection {
                        reason: "multiple primitives own the same selected source bytes",
                    });
                }
                groups[first].push(index);
                owners[index] = Some(first);
            } else if span.start <= start && ranges[after - 1].1 <= span.end {
                // Macro-generated enclosing ink can legitimately own the
                // whole call site. Keep its native handle and rewrite both
                // source boundaries, without claiming it as a numeric digit.
            } else {
                return Err(TexBindingError::AmbiguousSelection {
                    reason: "the selected run crosses an indivisible primitive's source span",
                });
            }
        }
        if groups.iter().any(Vec::is_empty) {
            return Err(TexBindingError::AmbiguousSelection {
                reason: "a selected occurrence contains no complete native ink",
            });
        }
        Ok((groups, owners))
    }

    fn replace_numbers(
        &mut self,
        stage: &mut Stage,
        literal: &str,
        selected: Option<usize>,
        format: DecimalNumber,
        book: &FontBook,
    ) -> Result<Vec<TexNumberBinding>, TexBindingError> {
        self.validate(stage)?;
        self.literal_ranges(literal)?;
        let value = literal
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .ok_or_else(|| TexBindingError::InvalidNumber {
                literal: literal.to_owned(),
            })?;
        self.replace_values(stage, literal, selected, (format, value), book)
    }

    fn replace_values<T: DecimalValue>(
        &mut self,
        stage: &mut Stage,
        literal: &str,
        selected: Option<usize>,
        (mut format, value): (DecimalNumber<T>, T),
        book: &FontBook,
    ) -> Result<Vec<TexNumberBinding<T>>, TexBindingError> {
        self.validate(stage)?;
        let ranges = self.literal_ranges(literal)?;
        let ranges = if let Some(index) = selected {
            vec![
                *ranges
                    .get(index)
                    .ok_or(TexBindingError::MissingOccurrence {
                        index,
                        count: ranges.len(),
                    })?,
            ]
        } else {
            ranges
        };
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        let (groups, owners) = self.selected_parts(&ranges)?;
        let retired = groups
            .iter()
            .flatten()
            .map(|&index| self.children[index])
            .collect::<Vec<_>>();
        let (source, replacement_spans) = rewrite_decimal_source(&self.spans.source, &ranges)?;
        let mut child_plan = Vec::with_capacity(self.children.len());
        let mut entries = Vec::with_capacity(self.spans.entries.len());
        for (index, &child) in self.children.iter().enumerate() {
            if let Some(occurrence) = owners[index] {
                if groups[occurrence][0] == index {
                    child_plan.push(FormulaPart::Number(occurrence));
                    entries.push(replacement_spans[occurrence]);
                }
            } else {
                child_plan.push(FormulaPart::Existing(child));
                if let Some(span) = self.spans.entries.get(index) {
                    entries.push(SpanMapEntry {
                        start: remap_source_boundary(span.start, &ranges, &replacement_spans),
                        end: remap_source_boundary(span.end, &ranges, &replacement_spans),
                        kind: span.kind,
                    });
                }
            }
        }
        // Canonical local coordinates make the first numeric update use the
        // exact same f32 conversion as the installed glyphs.
        format.set_value(value, book)?;
        let format = format.build(book)?;
        let mut prepared = Vec::with_capacity(groups.len());
        let mut point_count = 0;
        let mut member_count = 0;
        for group in &groups {
            let selected = group
                .iter()
                .map(|&index| self.children[index])
                .collect::<Vec<_>>();
            let mobject = format.with_live_paint(stage, selected[0])?;
            let points = detached_number_points(&mobject, &mut point_count, &mut member_count)?;
            let placement = fit_number_to_parts(stage, &selected, &points, &mut point_count)?;
            prepared.push((mobject, placement));
        }

        // No authored callback runs between the checks above and publication.
        // Fresh owned numeric trees cannot introduce a cycle; reused children
        // already belong to this root. Only one parent-list edit is published.
        let mut numbers = Vec::with_capacity(prepared.len());
        for (mobject, placement) in prepared {
            let mob = stage.add(mobject);
            for member in stage.family(mob) {
                stage.set_placement(member, placement)?;
            }
            numbers.push(TexNumberBinding {
                mob,
                decimal: format.clone(),
            });
        }
        let children = child_plan
            .into_iter()
            .map(|part| match part {
                FormulaPart::Existing(mob) => mob,
                FormulaPart::Number(index) => numbers[index].mob,
            })
            .collect::<Vec<_>>();
        stage.replace_children(self.root, &children)?;
        self.children = children;
        self.spans = SpanMapData {
            source: source.into(),
            entries,
        };
        self.numeric_slots
            .extend(numbers.iter().map(|number| number.mob));
        // Retire only the removed primitive leaves that nobody else owns.
        // Shared, separately rooted, and pinned handles keep Stage's normal
        // ownership and deferred-deletion semantics.
        for mob in retired {
            if stage
                .get(mob)
                .is_some_and(|entry| entry.parents().is_empty())
                && !stage.roots().contains(&mob)
            {
                // The just-checked live leaf cannot become stale here:
                // neither deletion nor publication invokes user callbacks.
                let _ = stage.delete(mob);
            }
        }
        Ok(numbers)
    }
}

enum FormulaPart {
    Existing(Mob),
    Number(usize),
}

fn tex_budget(count: usize, limit: usize, resource: &'static str) -> Result<(), TexBindingError> {
    if count > limit {
        Err(TexBindingError::BudgetExceeded { resource, limit })
    } else {
        Ok(())
    }
}

fn rewrite_decimal_source(
    source: &str,
    ranges: &[(usize, usize)],
) -> Result<(String, Vec<SpanMapEntry>), TexBindingError> {
    let removed: usize = ranges.iter().map(|&(start, end)| end - start).sum();
    let size = source.len() - removed + ranges.len() * DECIMAL_SOURCE_SLOT.len();
    tex_budget(
        size,
        MAX_TEX_BINDING_SOURCE_BYTES,
        "replacement source bytes",
    )?;
    let mut rewritten = String::with_capacity(size);
    let mut spans = Vec::with_capacity(ranges.len());
    let mut previous = 0;
    for &(start, end) in ranges {
        rewritten.push_str(&source[previous..start]);
        let start = rewritten.len();
        rewritten.push_str(DECIMAL_SOURCE_SLOT);
        spans.push(SpanMapEntry {
            start,
            end: rewritten.len(),
            kind: SpanKindU8::MathGlyph,
        });
        previous = end;
    }
    rewritten.push_str(&source[previous..]);
    Ok((rewritten, spans))
}

fn remap_source_boundary(
    position: usize,
    ranges: &[(usize, usize)],
    replacements: &[SpanMapEntry],
) -> usize {
    ranges
        .partition_point(|&(_, end)| end <= position)
        .checked_sub(1)
        .map_or(position, |index| {
            replacements[index].end + position - ranges[index].1
        })
}

fn detached_number_points(
    mobject: &Mobject,
    point_count: &mut usize,
    member_count: &mut usize,
) -> Result<Vec<Vec3>, TexBindingError> {
    let mut pending = vec![mobject];
    let mut points = Vec::new();
    while let Some(member) = pending.pop() {
        *member_count = member_count.saturating_add(1);
        tex_budget(
            *member_count,
            MAX_TEX_BINDING_PARTS,
            "replacement family members",
        )?;
        *point_count = point_count.saturating_add(member.buffer.len());
        tex_budget(
            *point_count,
            MAX_TEX_BINDING_POINTS,
            "point records examined",
        )?;
        if let Some(column) = member.buffer.read_column("point") {
            for xyz in column.as_chunks::<3>().0 {
                let point = [f64::from(xyz[0]), f64::from(xyz[1]), f64::from(xyz[2])];
                if !point.iter().all(|value| value.is_finite()) {
                    return Err(TexBindingError::InvalidGeometry {
                        reason: "a decimal glyph cannot be represented by finite f32 records",
                    });
                }
                points.push(point);
            }
        }
        // Admission precedes extending the traversal stack.
        tex_budget(
            member_count
                .saturating_add(pending.len())
                .saturating_add(member.submobjects.len()),
            MAX_TEX_BINDING_PARTS,
            "replacement family members",
        )?;
        pending.extend(member.submobjects.iter());
    }
    Ok(points)
}

#[derive(Clone, Copy)]
struct NumberBounds {
    min: Vec3,
    max: Vec3,
}

impl NumberBounds {
    fn from_points(points: impl IntoIterator<Item = Vec3>) -> Option<Self> {
        let mut points = points.into_iter();
        let first = points.next()?;
        let mut bounds = Self {
            min: first,
            max: first,
        };
        for point in points {
            for (axis, value) in point.into_iter().enumerate() {
                bounds.min[axis] = bounds.min[axis].min(value);
                bounds.max[axis] = bounds.max[axis].max(value);
            }
        }
        Some(bounds)
    }

    fn center(self) -> Vec3 {
        std::array::from_fn(|axis| 0.5 * self.min[axis] + 0.5 * self.max[axis])
    }
}

fn fit_number_to_parts(
    stage: &Stage,
    selected: &[Mob],
    number_points: &[Vec3],
    point_count: &mut usize,
) -> Result<Placement, TexBindingError> {
    let invalid = |reason| TexBindingError::InvalidGeometry { reason };
    let common = stage
        .get(selected[0])
        .ok_or(AnimError::StaleHandle(selected[0]))?
        .placement();
    let same_placement = selected.iter().all(|&mob| {
        stage
            .get(mob)
            .is_some_and(|entry| entry.placement().same_bits(common))
    });
    let outer = if same_placement {
        common
    } else {
        Placement::IDENTITY
    };
    let mut selected_points = Vec::new();
    for &mob in selected {
        let entry = stage.get(mob).ok_or(AnimError::StaleHandle(mob))?;
        *point_count = point_count.saturating_add(entry.buffer.len());
        tex_budget(
            *point_count,
            MAX_TEX_BINDING_POINTS,
            "point records examined",
        )?;
        if !entry
            .placement()
            .coefficients()
            .iter()
            .all(|value| value.is_finite())
        {
            return Err(invalid(
                "a selected glyph has nonfinite affine coefficients",
            ));
        }
        for point in stage.get_object_points(mob).unwrap_or_default() {
            let world = entry.placement().apply_point(point);
            if !point
                .iter()
                .chain(world.iter())
                .all(|value| value.is_finite())
            {
                return Err(invalid("a selected glyph has nonfinite points"));
            }
            selected_points.push(if same_placement { point } else { world });
        }
    }
    let target = NumberBounds::from_points(selected_points)
        .ok_or_else(|| invalid("the selected native primitives have no points"))?;
    let number = NumberBounds::from_points(number_points.iter().copied())
        .ok_or_else(|| invalid("the decimal has no measurable glyphs"))?;
    let width = number.max[0] - number.min[0];
    let target_width = target.max[0] - target.min[0];
    let scale = target_width / width;
    if !width.is_finite() || width <= 0.0 || !scale.is_finite() || scale <= 0.0 {
        return Err(invalid(
            "the selected run and decimal must have finite positive widths",
        ));
    }
    let number_center = number.center();
    let target_center = target.center();
    let translation = std::array::from_fn(|axis| target_center[axis] - scale * number_center[axis]);
    let placement = outer.compose(Placement::new(
        [[scale, 0.0, 0.0], [0.0, scale, 0.0], [0.0, 0.0, scale]],
        translation,
    ));
    if !placement
        .coefficients()
        .iter()
        .all(|value| value.is_finite())
        || number_points.iter().any(|&point| {
            !placement
                .apply_point(point)
                .iter()
                .all(|value| value.is_finite())
        })
    {
        return Err(invalid("the fitted numeric placement is not finite"));
    }
    Ok(placement)
}

/// `Tex` (Appendix A `mobject/svg/tex_mobject`): the math builder over
/// [`TexEngine`]. `TexText` (the same module's sibling) is the
/// text-mainland mode.
#[derive(Debug, Clone)]
pub struct Tex<'a> {
    source: &'a str,
    arguments: Option<&'a [&'a str]>,
    preamble: &'a str,
    mode: Mode,
    font_size: f64,
    font_size_for_unit_height: f64,
    style: Style,
    t2c: &'a [(&'a str, Srgb)],
    align: LineAlign,
}

impl<'a> Tex<'a> {
    /// A `Tex` with the Reference's defaults: display-style mathematics
    /// (the Reference wraps every `Tex` in `\begin{align*}`, which is display
    /// math), font size 48 over 144-per-unit, the tex style, no color map.
    /// Inline (text-style) mathematics is `.math_style(MathStyle::Text)`.
    #[must_use]
    pub fn new(source: &'a str) -> Self {
        Self {
            source,
            arguments: None,
            preamble: "",
            mode: Mode::Math(MathStyle::Display),
            font_size: DEFAULT_FONT_SIZE,
            font_size_for_unit_height: DEFAULT_FONT_SIZE_FOR_UNIT_HEIGHT,
            style: text_style(),
            t2c: &[],
            align: LineAlign::Left,
        }
    }

    /// Modern `Tex(*strings)`. Separate arguments with one space, trim the
    /// outside of the joined source, and lay it out once in context. Children
    /// stay in native emission order, including rules and drawn paths.
    #[must_use]
    pub fn from_parts(parts: &'a [&'a str]) -> Self {
        Self {
            arguments: Some(parts),
            ..Self::new("")
        }
    }

    /// Display-style mathematics (`\displaystyle`).
    #[must_use]
    pub fn display(mut self) -> Self {
        self.mode = Mode::Math(MathStyle::Display);
        self
    }

    /// The outer math style explicitly.
    #[must_use]
    pub fn math_style(mut self, style: MathStyle) -> Self {
        self.mode = Mode::Math(style);
        self
    }

    /// The `font_size=` surface.
    #[must_use]
    pub fn font_size(mut self, font_size: f64) -> Self {
        self.font_size = font_size;
        self
    }

    /// Native macro declarations applied only to this formula. Spans continue
    /// to address the original source, never the prepended definitions.
    #[must_use]
    pub fn preamble(mut self, preamble: &'a str) -> Self {
        self.preamble = preamble;
        self
    }

    /// The config's `tex.font_size_for_unit_height` — the font size at
    /// which "0" stands one manim unit tall.
    #[must_use]
    pub fn font_size_for_unit_height(mut self, fsuh: f64) -> Self {
        self.font_size_for_unit_height = fsuh;
        self
    }

    /// Replace the base style.
    #[must_use]
    pub fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }

    /// `tex_to_color_map` (`t2c`), applied by source identity through
    /// the span map; later entries win within the map.
    #[must_use]
    pub fn t2c(mut self, t2c: &'a [(&'a str, Srgb)]) -> Self {
        self.t2c = t2c;
        self
    }

    /// Typeset and build the family.
    ///
    /// # Errors
    ///
    /// [`TexMobjectError::Tex`]: an unsupported construct is fmd-math's
    /// precise, named, tier-tagged error at construction time — never
    /// silence, never garbage. [`TexMobjectError::Calibration`]: the
    /// math face roster maps no measurable "0".
    pub fn build(&self, engine: &TexEngine) -> Result<TexMobject, TexMobjectError> {
        if let Some(parts) = self.arguments {
            let joined = join_tex_arguments(parts)?;
            return self.build_source(engine, modern_expression(&joined));
        }
        self.build_source(engine, self.source)
    }

    /// Build the flat family and return its child ordinals for each positional
    /// argument. Repeated arguments are independent; empty or inkless arguments
    /// have empty groups. Each group contains complete primitives in emission
    /// order, with the same UTF-8 containment semantics as [Typeset::select].
    ///
    /// # Errors
    ///
    /// As [Self::build].
    pub fn build_with_argument_groups(
        &self,
        engine: &TexEngine,
    ) -> Result<(TexMobject, Vec<Vec<usize>>), TexMobjectError> {
        let Some(parts) = self.arguments else {
            let built = self.build(engine)?;
            let group = (0..built.len()).collect();
            return Ok((built, vec![group]));
        };
        let joined = join_tex_arguments(parts)?;
        let trimmed = joined.trim();
        let built = self.build_source(engine, modern_expression(&joined))?;
        let leading = joined.len() - joined.trim_start().len();
        let clip = |offset: usize| offset.saturating_sub(leading).min(trimmed.len());
        let mut offset = 0;
        let ranges = parts
            .iter()
            .map(|part| {
                let start = offset;
                offset += part.len();
                let range = fmn_tex::Span::new(clip(start), clip(offset));
                offset += 1; // separator before the next argument
                range
            })
            .collect::<Vec<_>>();
        let groups =
            fmn_tex::select_source_ranges(built.typeset.subs.iter().map(|sub| sub.span), &ranges);
        Ok((built, groups))
    }

    fn build_source(
        &self,
        engine: &TexEngine,
        source: &str,
    ) -> Result<TexMobject, TexMobjectError> {
        let typeset = engine.typeset_aligned(self.mode, source, self.preamble, self.align)?;
        let scale = calibrate(engine, self.font_size, self.font_size_for_unit_height)?;
        // tex_to_color_map, resolved to child ordinals before
        // construction: later entries win (the Reference's dict-update).
        let mut fills: Vec<Option<Srgb>> = vec![None; typeset.subs.len()];
        for (needle, color) in self.t2c {
            for occurrence in typeset.occurrences(needle) {
                for ord in occurrence {
                    fills[ord] = Some(*color);
                }
            }
        }
        let mut children = Vec::with_capacity(typeset.subs.len());
        for (ord, sub) in typeset.subs.iter().enumerate() {
            let mut style = self.style;
            // tex_to_color_map over the source's own `\color`, over the base
            // style (fm-tex-color-silent-i0p2; BN-05).
            let own = typeset.color(sub.prim).map(|c| Srgb {
                r: c.r,
                g: c.g,
                b: c.b,
            });
            if let Some(fill) = fills[ord].or(own) {
                style.fill_color = fill;
            }
            children.push(prim_child(engine, &typeset, sub, style, scale)?);
        }
        let vmob = VMobject::new()
            .with_style(self.style)
            .with_children(children);
        Ok(TexMobject { vmob, typeset })
    }
}

// Match the Reference's modern constructor, including the inkless hard-break
// sentinel for no arguments. Preflight the bytes before allocating the join.
fn join_tex_arguments(parts: &[&str]) -> Result<String, TexMobjectError> {
    let size = parts
        .iter()
        .try_fold(parts.len().saturating_sub(1), |n, part| {
            n.checked_add(part.len())
                .filter(|&size| size <= fmn_tex::TEX_PREAMBLE_SOURCE_MAX_BYTES)
        });
    if size.is_none() {
        return Err(TexMobjectError::InvalidParameter {
            name: "source",
            reason: "joined TeX arguments exceed the native source-size budget",
        });
    }
    Ok(parts.join(" "))
}

fn modern_expression(joined: &str) -> &str {
    match joined.trim() {
        "" => r"\\",
        body => body,
    }
}

/// `TexText` (Appendix A `mobject/svg/tex_mobject`): the text-mainland
/// sibling of [`Tex`] — prose with `$…$` math islands.
#[derive(Debug, Clone)]
pub struct TexText<'a> {
    inner: Tex<'a>,
}

impl<'a> TexText<'a> {
    /// A `TexText` with the Reference's defaults, including its
    /// `alignment="\centering"`: `\\`-split lines center.
    #[must_use]
    pub fn new(source: &'a str) -> Self {
        Self {
            inner: Tex {
                mode: Mode::Text,
                align: LineAlign::Center,
                ..Tex::new(source)
            },
        }
    }

    /// Modern `TexText(*strings)`, with the same flat argument selection as
    /// [Tex::from_parts] and the default centered text alignment.
    #[must_use]
    pub fn from_parts(parts: &'a [&'a str]) -> Self {
        let mut text = Self::new("");
        text.inner.arguments = Some(parts);
        text
    }

    /// The `font_size=` surface.
    #[must_use]
    pub fn font_size(mut self, font_size: f64) -> Self {
        self.inner = self.inner.font_size(font_size);
        self
    }

    /// Native macro declarations for this text-mainland request.
    #[must_use]
    pub fn preamble(mut self, preamble: &'a str) -> Self {
        self.inner = self.inner.preamble(preamble);
        self
    }

    /// The `alignment=` surface: how the `\\`-split lines align. The
    /// default is the Reference's `\centering` ([`LineAlign::Center`]).
    #[must_use]
    pub fn line_align(mut self, align: LineAlign) -> Self {
        self.inner.align = align;
        self
    }

    /// The config's `tex.font_size_for_unit_height`.
    #[must_use]
    pub fn font_size_for_unit_height(mut self, fsuh: f64) -> Self {
        self.inner = self.inner.font_size_for_unit_height(fsuh);
        self
    }

    /// Replace the base style.
    #[must_use]
    pub fn style(mut self, style: Style) -> Self {
        self.inner = self.inner.style(style);
        self
    }

    /// `tex_to_color_map` (`t2c`).
    #[must_use]
    pub fn t2c(mut self, t2c: &'a [(&'a str, Srgb)]) -> Self {
        self.inner = self.inner.t2c(t2c);
        self
    }

    /// Typeset and build the family.
    ///
    /// # Errors
    ///
    /// As [`Tex::build`].
    pub fn build(&self, engine: &TexEngine) -> Result<TexMobject, TexMobjectError> {
        self.inner.build(engine)
    }

    /// Build grouped source selections over the flat text family.
    ///
    /// # Errors
    ///
    /// As [Tex::build_with_argument_groups].
    pub fn build_with_argument_groups(
        &self,
        engine: &TexEngine,
    ) -> Result<(TexMobject, Vec<Vec<usize>>), TexMobjectError> {
        self.inner.build_with_argument_groups(engine)
    }
}

/// The legacy one-string TeX constructor (old_tex_mobject.py).
///
/// Unlike [OldTex], this builds a flat primitive family. Fragment repairs
/// are local to this constructor: ordinary [Tex] remains strict. The
/// authored string is available through [Self::get_tex]; the returned
/// [TexMobject::typeset] retains the normalized source actually typeset,
/// so source selection and matching retain valid byte spans.
///
/// The supplied [TexEngine] selects the native preamble pack. There is no
/// SVG round trip or external TeX process.
#[derive(Debug, Clone)]
pub struct SingleStringTex<'a> {
    inner: Tex<'a>,
    height: Option<f64>,
    organize_left_to_right: bool,
    text_align: LineAlign,
}

impl<'a> SingleStringTex<'a> {
    /// Display mathematics at font size 48, with no explicit height.
    #[must_use]
    pub fn new(source: &'a str) -> Self {
        Self {
            inner: Tex::new(source),
            height: None,
            organize_left_to_right: false,
            text_align: LineAlign::Center,
        }
    }

    /// The original string, before legacy fragment repair.
    #[must_use]
    pub fn get_tex(&self) -> &'a str {
        self.inner.source
    }

    /// Select display mathematics or text mainland with math islands.
    #[must_use]
    pub fn math_mode(mut self, math_mode: bool) -> Self {
        self.inner.mode = if math_mode {
            Mode::Math(MathStyle::Display)
        } else {
            Mode::Text
        };
        self
    }

    /// The Reference's font-size setting.
    #[must_use]
    pub fn font_size(mut self, font_size: f64) -> Self {
        self.inner.font_size = font_size;
        self
    }

    /// Native font-size calibration, in font units per scene unit.
    #[must_use]
    pub fn font_size_for_unit_height(mut self, value: f64) -> Self {
        self.inner.font_size_for_unit_height = value;
        self
    }

    /// Explicit uniform height. Zero collapses ink; empty fragments stay empty.
    #[must_use]
    pub fn height(mut self, height: f64) -> Self {
        self.height = Some(height);
        self
    }

    /// Native macro declarations for this request.
    #[must_use]
    pub fn preamble(mut self, preamble: &'a str) -> Self {
        self.inner.preamble = preamble;
        self
    }

    /// Replace the base fill/stroke style.
    #[must_use]
    pub fn style(mut self, style: Style) -> Self {
        self.inner.style = style;
        self
    }

    /// Colour native source spans in the normalized expression.
    #[must_use]
    pub fn t2c(mut self, t2c: &'a [(&'a str, Srgb)]) -> Self {
        self.inner.t2c = t2c;
        self
    }

    /// Text-line alignment. Display mathematics ignores the Reference's
    /// outer text declaration and retains its left alignment.
    #[must_use]
    pub fn line_align(mut self, align: LineAlign) -> Self {
        self.text_align = align;
        self
    }

    /// Stable-sort primitives by horizontal centre after construction.
    /// Source spans and serialized emission order move with the geometry.
    #[must_use]
    pub fn organize_left_to_right(mut self, organize: bool) -> Self {
        self.organize_left_to_right = organize;
        self
    }

    /// Normalize an independently typeset legacy fragment.
    ///
    /// Empty input, a lone substack command, and orphan array markers have
    /// the Reference's explicit blank-fragment behavior. Other unsupported
    /// constructs still reach the native parser and retain its named error.
    #[must_use]
    pub fn get_modified_expression(&self, source: &str) -> String {
        Self::modify_special_strings(source)
    }

    /// The legacy fragment-repair rules, without invoking a typesetter.
    #[must_use]
    pub fn modify_special_strings(source: &str) -> String {
        let mut tex = source.trim().to_owned();
        if matches!(tex.as_str(), r"\over" | r"\overline" | r"\sqrt" | r"\sqrt{")
            || tex.ends_with('_')
            || tex.ends_with('^')
            || tex.ends_with("dot")
        {
            tex.push_str(r"{\quad}");
        }
        if tex == r"\overset" {
            tex.push_str(r"{\quad}{\quad}");
        }
        if tex.is_empty() || tex == r"\substack" {
            tex = r"\quad".to_owned();
        }
        if tex.starts_with(r"\\") {
            tex = tex.replace(r"\\", r"\quad\\");
        }
        tex = Self::balance_braces(&tex);
        tex = Self::repair_unpaired_delimiters(tex);
        if tex.contains(r"\begin{array}") != tex.contains(r"\end{array}") {
            tex.clear();
        }
        tex
    }

    fn repair_unpaired_delimiters(tex: String) -> String {
        let mut markers = Vec::new();
        let mut lefts = 0;
        let mut rights = 0;
        let mut cursor = 0;
        while let Some(ch) = tex[cursor..].chars().next() {
            if ch != '\\' {
                cursor += ch.len_utf8();
                continue;
            }
            let tail = &tex[cursor..];
            let marker = if tail.starts_with(r"\left") {
                Some((5, true))
            } else if tail.starts_with(r"\right") {
                Some((6, false))
            } else {
                None
            };
            if let Some((len, left)) = marker.filter(|&(len, _)| {
                tail[len..]
                    .chars()
                    .next()
                    .is_some_and(|next| "(){}[]|.\\".contains(next))
            }) {
                markers.push((cursor, cursor + len));
                if left {
                    lefts += 1;
                } else {
                    rights += 1;
                }
                cursor += len;
            } else {
                // Consume an escaped control symbol as a unit, so a doubled
                // backslash does not start a delimiter command.
                cursor += 1;
                if let Some(escaped) = tex[cursor..].chars().next() {
                    cursor += escaped.len_utf8();
                }
            }
        }
        if lefts == rights {
            return tex;
        }
        let mut repaired = String::with_capacity(tex.len());
        let mut copied = 0;
        for (start, end) in markers {
            repaired.push_str(&tex[copied..start]);
            repaired.push_str(r"\big");
            copied = end;
        }
        repaired.push_str(&tex[copied..]);
        repaired
    }

    /// Balance grouping braces without mutating the string being scanned.
    /// Escaped braces stay literal; a doubled backslash does not escape the
    /// following brace. The implementation is linear in the input size.
    #[must_use]
    pub fn balance_braces(source: &str) -> String {
        let mut depth = 0;
        let mut missing_open = 0;
        let mut escaped = false;
        for ch in source.chars() {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '{' => depth += 1,
                '}' if depth > 0 => depth -= 1,
                '}' => missing_open += 1,
                _ => {}
            }
        }
        let mut balanced = String::new();
        balanced.extend(std::iter::repeat_n('{', missing_open));
        balanced.push_str(source);
        balanced.extend(std::iter::repeat_n('}', depth));
        balanced
    }

    /// Typeset the repaired fragment and build its flat native family.
    ///
    /// # Errors
    ///
    /// Invalid dimensions or an over-budget source fail before layout.
    /// Resulting coordinates must fit the native f32 record representation.
    /// Other failures are the precise native errors from [Tex::build].
    pub fn build(&self, engine: &TexEngine) -> Result<TexMobject, TexMobjectError> {
        validate_tex_size(self.inner.font_size, self.inner.font_size_for_unit_height)?;
        if self
            .height
            .is_some_and(|height| !height.is_finite() || height < 0.0)
        {
            return Err(TexMobjectError::InvalidParameter {
                name: "height",
                reason: "must be finite and non-negative",
            });
        }
        if self.inner.source.len() > fmn_tex::TEX_PREAMBLE_SOURCE_MAX_BYTES {
            return Err(TexMobjectError::InvalidParameter {
                name: "source",
                reason: "exceeds the native TeX source-size budget",
            });
        }
        let source = self.get_modified_expression(self.inner.source);
        if source.len() > fmn_tex::TEX_PREAMBLE_SOURCE_MAX_BYTES {
            return Err(TexMobjectError::InvalidParameter {
                name: "source",
                reason: "fragment repairs exceed the native TeX source-size budget",
            });
        }
        let request = Tex {
            source: &source,
            align: if matches!(self.inner.mode, Mode::Text) {
                self.text_align
            } else {
                LineAlign::Left
            },
            ..self.inner.clone()
        };
        let mut built = request.build(engine)?;
        validate_tex_geometry(&built.vmob)?;
        if let Some(height) = self.height {
            built.vmob = built.vmob.with_height(height, false);
            validate_tex_geometry(&built.vmob)?;
        }
        if self.organize_left_to_right {
            // Reordering only geometry would corrupt source selection and
            // matching. The codec also requires subs and order to agree.
            let mut rows: Vec<_> = built
                .vmob
                .children()
                .iter()
                .cloned()
                .zip(std::mem::take(&mut built.typeset.subs))
                .zip(std::mem::take(&mut built.typeset.layout.order))
                .collect();
            rows.sort_by(|((a, _), _), ((b, _), _)| {
                a.center_point()[0]
                    .partial_cmp(&b.center_point()[0])
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let mut children = Vec::with_capacity(rows.len());
            for ((child, sub), placed) in rows {
                children.push(child);
                built.typeset.subs.push(sub);
                built.typeset.layout.order.push(placed);
            }
            built.vmob = VMobject::new()
                .with_style(built.vmob.style())
                .with_children(children);
        }
        Ok(built)
    }
}

/// A preset-string TexText constructor (Appendix A, mobject/svg/special_tex).
///
/// The Reference supplies the string and colour as subclass attributes.
/// [Self::from_preset] supplies those same values explicitly in Rust;
/// subsequent [Self::color] or [Self::style] calls override the default.
/// Text/math source spans, flat child indexing and preambles remain those
/// of [TexText]. Checkmark and Exmark keep their native drawn constructors.
#[derive(Debug, Clone)]
pub struct TexTextFromPresetString<'a> {
    inner: TexText<'a>,
}

impl<'a> Default for TexTextFromPresetString<'a> {
    fn default() -> Self {
        Self::new("")
    }
}

impl<'a> TexTextFromPresetString<'a> {
    /// A preset with the Reference base class's white default colour.
    #[must_use]
    pub fn new(source: &'a str) -> Self {
        Self {
            inner: TexText::new(source),
        }
    }

    /// Supply the preset's tex and default_color attributes.
    #[must_use]
    pub fn from_preset(source: &'a str, default_color: Srgb) -> Self {
        Self::new(source).color(default_color)
    }

    /// The preset source, before native layout.
    #[must_use]
    pub fn get_tex(&self) -> &'a str {
        self.inner.inner.source
    }

    /// Override the preset colour, retaining other style settings.
    #[must_use]
    pub fn color(mut self, color: Srgb) -> Self {
        self.inner.inner.style = self.inner.inner.style.color(color);
        self
    }

    /// Replace the base style, overriding the preset's defaults.
    #[must_use]
    pub fn style(mut self, style: Style) -> Self {
        self.inner = self.inner.style(style);
        self
    }

    /// The Reference's font-size setting.
    #[must_use]
    pub fn font_size(mut self, font_size: f64) -> Self {
        self.inner = self.inner.font_size(font_size);
        self
    }

    /// Native font-size calibration, in font units per scene unit.
    #[must_use]
    pub fn font_size_for_unit_height(mut self, value: f64) -> Self {
        self.inner = self.inner.font_size_for_unit_height(value);
        self
    }

    /// Native macro declarations applied only to this request.
    #[must_use]
    pub fn preamble(mut self, preamble: &'a str) -> Self {
        self.inner = self.inner.preamble(preamble);
        self
    }

    /// Alignment of explicit lines in the text mainland.
    #[must_use]
    pub fn line_align(mut self, align: LineAlign) -> Self {
        self.inner = self.inner.line_align(align);
        self
    }

    /// Source-span colours, applied after the preset's base colour.
    #[must_use]
    pub fn t2c(mut self, t2c: &'a [(&'a str, Srgb)]) -> Self {
        self.inner = self.inner.t2c(t2c);
        self
    }

    /// Build through the same native text/math path as [TexText].
    ///
    /// # Errors
    ///
    /// Invalid dimensions or nonfinite/out-of-range coordinates refuse;
    /// other failures are the precise native errors from [TexText::build].
    pub fn build(&self, engine: &TexEngine) -> Result<TexMobject, TexMobjectError> {
        validate_tex_size(
            self.inner.inner.font_size,
            self.inner.inner.font_size_for_unit_height,
        )?;
        let built = self.inner.build(engine)?;
        validate_tex_geometry(&built.vmob)?;
        Ok(built)
    }
}

fn validate_tex_size(font_size: f64, calibration: f64) -> Result<(), TexMobjectError> {
    for (name, value) in [
        ("font_size", font_size),
        ("font_size_for_unit_height", calibration),
    ] {
        if !value.is_finite() || value <= 0.0 {
            return Err(TexMobjectError::InvalidParameter {
                name,
                reason: "must be finite and positive",
            });
        }
    }
    let scale = font_size / calibration;
    if !scale.is_finite() || scale == 0.0 {
        return Err(TexMobjectError::InvalidParameter {
            name: "font_size_for_unit_height",
            reason: "must give a finite positive font-size calibration ratio",
        });
    }
    Ok(())
}

fn validate_tex_geometry(vmob: &VMobject) -> Result<(), TexMobjectError> {
    if vmob
        .points()
        .iter()
        .flatten()
        .any(|value| !value.is_finite() || value.abs() > f64::from(f32::MAX))
    {
        return Err(TexMobjectError::InvalidParameter {
            name: "geometry",
            reason: "font size or height produces coordinates outside finite native f32 records",
        });
    }
    for child in vmob.children() {
        validate_tex_geometry(child)?;
    }
    Ok(())
}

/// `OldTex` / `OldTexText` (old_tex_mobject.py): the legacy multi-argument
/// Tex whose submobjects are **one group per argument** — `old_tex[1]` is
/// the whole second argument, not its first glyph (contrast `Tex`'s flat
/// glyph family).
///
/// The Reference typesets the joined string, then re-typesets every argument
/// on its own (`SingleStringTex`) and slices the full glyph run by those
/// counts — which silently misassigns glyphs whenever the parts lay out
/// differently in context. Here the joined string is typeset once and every
/// primitive joins the argument whose byte range holds its source span
/// start, the native provenance (§11.3). Arguments are first split around
/// every `isolate` / `tex_to_color_map` substring, as the Reference's
/// `break_up_tex_strings` does; arguments that are blank or draw nothing
/// form no group when there are multiple arguments. A single argument is
/// one group of every glyph, including an empty group when it draws no ink.
///
/// `math_mode` true is `OldTex` (display mathematics, the Reference's
/// `align*`); false is `OldTexText` (text mainland with `$…$` islands).
#[derive(Debug, Clone)]
pub struct OldTex<'a> {
    strings: Vec<&'a str>,
    arg_separator: &'a str,
    isolate: Vec<&'a str>,
    t2c: &'a [(&'a str, Srgb)],
    math_mode: bool,
    align: LineAlign,
    font_size: f64,
    preamble: &'a str,
    style: Style,
}

/// A built [`OldTex`]: the grouped family plus each group's argument.
#[derive(Debug, Clone)]
pub struct OldTexMobject {
    /// One child per drawn argument, each a group of that argument's
    /// primitives in emission order. Layout coordinates; converting into a
    /// [`Mobject`] centres it, as the Reference's constructor does.
    pub vmob: VMobject,
    /// Group `i`'s argument, stripped (`old_tex[i].get_tex()`).
    pub tex_strings: Vec<String>,
    /// The typeset of the joined string.
    pub typeset: Typeset,
}

impl OldTexMobject {
    /// `get_parts_by_tex(tex, substring=True)`: the group indices whose
    /// argument contains `tex` (or equals it when `substring` is false).
    #[must_use]
    pub fn parts_by_tex(&self, tex: &str, substring: bool) -> Vec<usize> {
        self.tex_strings
            .iter()
            .enumerate()
            .filter(|(_, part)| {
                if substring {
                    part.contains(tex)
                } else {
                    part.as_str() == tex
                }
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// `get_part_by_tex`: the first match of [`Self::parts_by_tex`].
    #[must_use]
    pub fn part_by_tex(&self, tex: &str) -> Option<usize> {
        self.parts_by_tex(tex, true).first().copied()
    }
}

impl From<OldTexMobject> for Mobject {
    fn from(t: OldTexMobject) -> Self {
        t.vmob.moved_to([0.0; 3]).into()
    }
}

impl<'a> OldTex<'a> {
    /// `OldTex(*tex_strings)` with the Reference's defaults: no separator,
    /// display mathematics, font size 48.
    #[must_use]
    pub fn new(strings: &[&'a str]) -> Self {
        Self {
            strings: strings.to_vec(),
            arg_separator: "",
            isolate: Vec::new(),
            t2c: &[],
            math_mode: true,
            align: LineAlign::Center,
            font_size: DEFAULT_FONT_SIZE,
            preamble: "",
            style: text_style(),
        }
    }

    /// `OldTexText(*tex_strings)`: the same grouping over text mainland.
    #[must_use]
    pub fn text(strings: &[&'a str]) -> Self {
        Self {
            math_mode: false,
            ..Self::new(strings)
        }
    }

    /// Align hard-broken lines in text mode. Display mathematics retains
    /// the positioning of its own math environment.
    #[must_use]
    pub fn line_align(mut self, align: LineAlign) -> Self {
        self.align = align;
        self
    }

    /// The `arg_separator=` surface, joined between arguments.
    #[must_use]
    pub fn arg_separator(mut self, separator: &'a str) -> Self {
        self.arg_separator = separator;
        self
    }

    /// The `isolate=` surface: substrings split out as their own groups.
    #[must_use]
    pub fn isolate(mut self, isolate: &[&'a str]) -> Self {
        self.isolate = isolate.to_vec();
        self
    }

    /// `tex_to_color_map`: its keys are isolated, and every group whose
    /// argument contains a key takes that colour (later entries win).
    #[must_use]
    pub fn t2c(mut self, t2c: &'a [(&'a str, Srgb)]) -> Self {
        self.t2c = t2c;
        self
    }

    /// The `font_size=` surface.
    #[must_use]
    pub fn font_size(mut self, font_size: f64) -> Self {
        self.font_size = font_size;
        self
    }

    /// Native macro declarations for the joined request.
    #[must_use]
    pub fn preamble(mut self, preamble: &'a str) -> Self {
        self.preamble = preamble;
        self
    }

    /// Replace the base style.
    #[must_use]
    pub fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }

    /// `break_up_tex_strings`: split each argument around every isolated
    /// substring (kept as its own piece), dropping empty pieces. The
    /// Reference's regex alternation takes the leftmost match, and the
    /// earliest-listed substring among those starting there.
    fn pieces(&self) -> Vec<&'a str> {
        let needles: Vec<&str> = self
            .isolate
            .iter()
            .copied()
            .chain(self.t2c.iter().map(|(needle, _)| *needle))
            .filter(|needle| !needle.is_empty())
            .collect();
        if needles.is_empty() {
            return self.strings.clone();
        }
        let mut pieces = Vec::new();
        for &string in &self.strings {
            let mut rest = string;
            loop {
                let next = needles
                    .iter()
                    .filter_map(|needle| rest.find(needle).map(|at| (at, *needle)))
                    .min_by_key(|(at, _)| *at);
                let Some((at, needle)) = next else {
                    pieces.push(rest);
                    break;
                };
                pieces.push(&rest[..at]);
                pieces.push(&rest[at..at + needle.len()]);
                rest = &rest[at + needle.len()..];
            }
        }
        pieces.retain(|piece| !piece.is_empty());
        pieces
    }

    /// Typeset the joined string and group its primitives by argument.
    ///
    /// # Errors
    ///
    /// As [`Tex::build`]: the joined string must typeset as a whole.
    pub fn build(&self, engine: &TexEngine) -> Result<OldTexMobject, TexMobjectError> {
        let pieces = self.pieces();
        let joined = pieces.join(self.arg_separator);
        let tex = Tex {
            source: &joined,
            arguments: None,
            preamble: self.preamble,
            mode: if self.math_mode {
                Mode::Math(MathStyle::Display)
            } else {
                Mode::Text
            },
            font_size: self.font_size,
            font_size_for_unit_height: DEFAULT_FONT_SIZE_FOR_UNIT_HEIGHT,
            style: self.style,
            t2c: &[],
            align: if self.math_mode {
                LineAlign::Left
            } else {
                self.align
            },
        };
        let built = tex.build(engine)?;
        // Each piece's byte range in the joined source.
        let mut ranges = Vec::with_capacity(pieces.len());
        let mut offset = 0;
        for piece in &pieces {
            ranges.push(offset..offset + piece.len());
            offset += piece.len() + self.arg_separator.len();
        }
        let mut members: Vec<Vec<VMobject>> = vec![Vec::new(); pieces.len()];
        for (sub, child) in built.typeset.subs.iter().zip(built.vmob.children()) {
            // The piece holding the span start; a span starting inside a
            // separator belongs to the piece before it.
            let start = sub.span.start;
            let index = ranges
                .iter()
                .rposition(|range| range.start <= start)
                .unwrap_or(0);
            if let Some(group) = members.get_mut(index) {
                group.push(child.clone());
            }
        }
        let mut groups = Vec::new();
        let mut tex_strings = Vec::new();
        for (piece, children) in pieces.iter().zip(members) {
            let stripped = piece.trim();
            if pieces.len() != 1 && (stripped.is_empty() || children.is_empty()) {
                continue;
            }
            let mut group = VMobject::new()
                .with_style(self.style)
                .with_children(children);
            for (needle, color) in self.t2c {
                if stripped.contains(needle) {
                    let color = *color;
                    group = group.map_style_deep(move |style| style.color(color));
                }
            }
            groups.push(group);
            tex_strings.push(stripped.to_owned());
        }
        Ok(OldTexMobject {
            vmob: VMobject::new().with_style(self.style).with_children(groups),
            tex_strings,
            typeset: built.typeset,
        })
    }
}

/// The legacy grouped text constructor (old_tex_mobject.py).
///
/// This is [OldTex]'s text-mainland preset, preserving one direct child per
/// argument and the same substring grouping/colouring. It is distinct from
/// [TexText], whose children are the flat glyph/rule/path sequence.
#[derive(Debug, Clone)]
pub struct OldTexText<'a> {
    inner: OldTex<'a>,
}

impl<'a> OldTexText<'a> {
    /// Grouped prose with math islands, no separator and font size 48.
    #[must_use]
    pub fn new(strings: &[&'a str]) -> Self {
        Self {
            inner: OldTex::text(strings),
        }
    }

    /// The Reference permits this text preset to opt into mathematics.
    #[must_use]
    pub fn math_mode(mut self, math_mode: bool) -> Self {
        self.inner.math_mode = math_mode;
        self
    }

    /// Align the lines of grouped prose; the default is centered.
    #[must_use]
    pub fn line_align(mut self, align: LineAlign) -> Self {
        self.inner = self.inner.line_align(align);
        self
    }

    /// Text inserted between arguments before the one native layout pass.
    #[must_use]
    pub fn arg_separator(mut self, separator: &'a str) -> Self {
        self.inner = self.inner.arg_separator(separator);
        self
    }

    /// Substrings split out as independent argument groups.
    #[must_use]
    pub fn isolate(mut self, isolate: &[&'a str]) -> Self {
        self.inner = self.inner.isolate(isolate);
        self
    }

    /// Colour whole isolated groups, using the legacy selection contract.
    #[must_use]
    pub fn t2c(mut self, t2c: &'a [(&'a str, Srgb)]) -> Self {
        self.inner = self.inner.t2c(t2c);
        self
    }

    /// The Reference's font-size setting.
    #[must_use]
    pub fn font_size(mut self, font_size: f64) -> Self {
        self.inner = self.inner.font_size(font_size);
        self
    }

    /// Native macro declarations for the joined source.
    #[must_use]
    pub fn preamble(mut self, preamble: &'a str) -> Self {
        self.inner = self.inner.preamble(preamble);
        self
    }

    /// Replace the complete base style.
    #[must_use]
    pub fn style(mut self, style: Style) -> Self {
        self.inner = self.inner.style(style);
        self
    }

    /// Build the grouped family through [OldTex]'s native implementation.
    ///
    /// # Errors
    ///
    /// Invalid font size or nonfinite/out-of-range coordinates refuse;
    /// other failures are the precise native errors from [OldTex::build].
    pub fn build(&self, engine: &TexEngine) -> Result<OldTexMobject, TexMobjectError> {
        validate_tex_size(self.inner.font_size, DEFAULT_FONT_SIZE_FOR_UNIT_HEIGHT)?;
        let built = self.inner.build(engine)?;
        validate_tex_geometry(&built.vmob)?;
        Ok(built)
    }
}

/// The ems→scene-units scale, calibrated the Reference's way: typeset a
/// reference "0" and scale so its height is
/// `font_size / font_size_for_unit_height`. The "0" is text, as the
/// Reference's `latex_to_svg("0")` sets it in its text font, not in math,
/// whose family 0 is cmr10 itself (fm-8zy2). The height is the "0"'s ink,
/// as the Reference's `get_svg_content_height` measures the rendered SVG's
/// content, not TeX's box (cmr10's 0.644 em, below the ink's overshoot).
pub(crate) fn calibrate(
    engine: &TexEngine,
    font_size: f64,
    fsuh: f64,
) -> Result<f64, TexMobjectError> {
    let request = fmn_tex::TypesetRequest::calibration();
    let probe = engine.typeset_aligned(
        request.mode,
        request.source,
        request.preamble,
        request.align,
    )?;
    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    for sub in &probe.subs {
        for contour in engine.resolve_prim(&probe, sub.prim)? {
            let (lo, hi) = contour_y_extent(&contour);
            low = low.min(lo);
            high = high.max(hi);
        }
    }
    let height = high - low;
    if !height.is_finite() || height <= 0.0 {
        return Err(TexMobjectError::Calibration);
    }
    Ok(font_size / (fsuh * height))
}

/// A contour's vertical ink extent: its line ends, and each quad's true
/// extremum where the curve bulges past its ends.
fn contour_y_extent(contour: &PathContour) -> (f64, f64) {
    let mut at = contour.start.1;
    let (mut lo, mut hi) = (at, at);
    for seg in &contour.segments {
        let to = match *seg {
            PathSeg::Line { to } => to.1,
            PathSeg::Quad { ctrl, to } => {
                let denom = at - 2.0 * ctrl.1 + to.1;
                if denom != 0.0 {
                    let t = (at - ctrl.1) / denom;
                    if t > 0.0 && t < 1.0 {
                        let y = (1.0 - t) * (1.0 - t) * at
                            + 2.0 * (1.0 - t) * t * ctrl.1
                            + t * t * to.1;
                        lo = lo.min(y);
                        hi = hi.max(y);
                    }
                }
                to.1
            }
        };
        lo = lo.min(to);
        hi = hi.max(to);
        at = to;
    }
    (lo, hi)
}

/// One `Sub` child: its resolved contours as a positioned [`QuadPath`],
/// scaled to scene units. A primitive with no contours keeps its slot
/// as an empty child — ordinals never shift.
fn prim_child(
    engine: &TexEngine,
    typeset: &Typeset,
    sub: &fmn_tex::Sub,
    style: Style,
    scale: f64,
) -> Result<VMobject, TexMobjectError> {
    let contours = engine.resolve_prim(typeset, sub.prim)?;
    if contours.is_empty() {
        return Ok(VMobject::new().with_style(style));
    }
    let mut path = QuadPath::new();
    for contour in &contours {
        append_contour(&mut path, contour, scale)?;
    }
    // The Reference's TeX glyphs, rules and drawn paths run
    // counter-clockwise, outer contour first, holes clockwise (fm-hc78).
    path.ensure_positive_contour_orientation();
    Ok(VMobject::from_path(&path).with_style(style))
}

/// Append one resolved contour as a subpath — the break convention
/// (`start_new_path`'s handle-on-anchor marker) is the geometry
/// kernel's own, so counters and multi-contour constructions compile
/// correctly downstream (fm-ig3).
fn append_contour(
    path: &mut QuadPath,
    contour: &PathContour,
    scale: f64,
) -> Result<(), TexMobjectError> {
    let v = |x: f64, y: f64| -> Vec3 { [x * scale, y * scale, 0.0] };
    let geometry = |e: fmn_geom::GeomError| TexMobjectError::Geometry {
        what: format!("{e:?}"),
    };
    path.start_new_path(v(contour.start.0, contour.start.1));
    for seg in &contour.segments {
        match seg {
            PathSeg::Line { to } => {
                path.add_line_to(v(to.0, to.1), true).map_err(geometry)?;
            }
            PathSeg::Quad { ctrl, to } => {
                path.add_quadratic_bezier_curve_to(v(ctrl.0, ctrl.1), v(to.0, to.1), true)
                    .map_err(geometry)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fmn_core::constants::{BLUE, RED};
    use fmn_mobject::Stage;
    use fmn_tex::Prim;

    fn engine() -> TexEngine {
        TexEngine::new("fmd-math/pack/default", None).expect("engine")
    }

    #[test]
    fn single_string_tex_repairs_only_the_legacy_fragment_surface() {
        for (source, expected) in [
            ("  x^2  ", "x^2"),
            ("", r"\quad"),
            (r"\sqrt", r"\sqrt{\quad}"),
            (r"\sqrt{", r"\sqrt{{\quad}}"),
            ("x_", r"x_{\quad}"),
            ("x^", r"x^{\quad}"),
            (r"\dot", r"\dot{\quad}"),
            (r"\overset", r"\overset{\quad}{\quad}"),
            (r"\substack", r"\quad"),
            (r"\\x\\y", r"\quad\\x\quad\\y"),
            (r"\left(x", r"\big(x"),
            (r"x\right)", r"x\big)"),
            (r"\left(x\right)", r"\left(x\right)"),
            (
                r"\left(\leftarrow x\rightarrow",
                r"\big(\leftarrow x\rightarrow",
            ),
            (r"\begin{array}{c}", ""),
            (r"x\end{array}", ""),
        ] {
            assert_eq!(
                SingleStringTex::modify_special_strings(source),
                expected,
                "{source:?}"
            );
        }
        for (source, expected) in [
            ("{{x", "{{x}}"),
            ("x}}", "{{x}}"),
            ("}α{", "{}α{}"),
            (r"\{x\}", r"\{x\}"),
            (r"\\{x", r"\\{x}"),
        ] {
            assert_eq!(SingleStringTex::balance_braces(source), expected);
        }
        let engine = engine();
        let authored = "  x^  ";
        let builder = SingleStringTex::new(authored);
        assert_eq!(builder.get_tex(), authored);
        let repaired = builder.build(&engine).expect("legacy repair");
        let explicit = Tex::new(r"x^{\quad}")
            .build(&engine)
            .expect("explicit formula");
        assert_eq!(repaired.typeset.source, r"x^{\quad}");
        assert_eq!(dump_family(&repaired.vmob), dump_family(&explicit.vmob));
        assert_eq!(repaired.occurrences("x"), explicit.occurrences("x"));
        assert!(
            SingleStringTex::new(" \t ")
                .build(&engine)
                .unwrap()
                .is_empty()
        );
        let ordinary = TexTextFromPresetString::new(r"\not_a_native_command")
            .build(&engine)
            .expect_err("modern presets do not hide unsupported constructs");
        assert!(matches!(ordinary, TexMobjectError::Tex(_)));
    }

    #[test]
    fn single_string_tex_matches_native_modes_style_size_and_placement() {
        let engine = engine();
        let colors = [("x", BLUE)];
        let single = SingleStringTex::new(r"area $x^2$")
            .math_mode(false)
            .font_size(36.0)
            .style(text_style().color(RED))
            .t2c(&colors)
            .build(&engine)
            .expect("text mainland");
        let modern = TexText::new(r"area $x^2$")
            .font_size(36.0)
            .style(text_style().color(RED))
            .t2c(&colors)
            .build(&engine)
            .expect("modern text");
        assert_eq!(dump_family(&single.vmob), dump_family(&modern.vmob));
        assert_eq!(
            single.typeset.to_bytes().unwrap(),
            modern.typeset.to_bytes().unwrap()
        );
        let x = single.occurrences("x")[0][0];
        assert_eq!(single.vmob.children()[x].style().fill_color, BLUE);
        assert_eq!(single.vmob.style().fill_color, RED);

        let short = SingleStringTex::new("Ag")
            .height(2.0)
            .build(&engine)
            .unwrap();
        let large = SingleStringTex::new("Ag")
            .font_size(96.0)
            .height(2.0)
            .build(&engine)
            .unwrap();
        assert!((short.vmob.length_over_dim(1) - 2.0).abs() < 1e-12);
        assert!((large.vmob.length_over_dim(1) - 2.0).abs() < 1e-12);
        let mut stage = Stage::new();
        let mob = stage.add(short);
        assert!(
            stage
                .get_center(mob)
                .iter()
                .all(|coordinate| coordinate.abs() < 1e-6)
        );
        let collapsed = SingleStringTex::new("x")
            .height(0.0)
            .build(&engine)
            .unwrap();
        assert_eq!(collapsed.vmob.length_over_dim(1), 0.0);
    }

    #[test]
    fn single_string_tex_keeps_unicode_spans_and_text_line_alignment() {
        let engine = engine();
        let authored = "\u{2003}α + β \t";
        let builder = SingleStringTex::new(authored);
        assert_eq!(builder.get_tex(), authored);
        let built = builder.build(&engine).unwrap();
        assert_eq!(built.typeset.source, "α + β");
        for sub in &built.typeset.subs {
            assert!(
                built
                    .typeset
                    .source
                    .get(sub.span.start..sub.span.end)
                    .is_some()
            );
        }
        for needle in ["α", "β"] {
            let ordinals: Vec<_> = built.occurrences(needle).into_iter().flatten().collect();
            assert!(!ordinals.is_empty(), "{needle} retains ink");
            for ordinal in ordinals {
                assert!(!built.vmob.children()[ordinal].points().is_empty());
            }
        }
        for align in [LineAlign::Left, LineAlign::Center, LineAlign::Right] {
            let single = SingleStringTex::new(r"long line\\x")
                .math_mode(false)
                .line_align(align)
                .build(&engine)
                .unwrap();
            let ordinary = TexText::new(r"long line\\x")
                .line_align(align)
                .build(&engine)
                .unwrap();
            assert_eq!(dump_family(&single.vmob), dump_family(&ordinary.vmob));
        }
    }

    #[test]
    fn single_string_tex_sort_keeps_geometry_spans_and_codec_in_one_order() {
        let engine = engine();
        let colors = [("z", RED), ("a", BLUE)];
        let ordinary = SingleStringTex::new(r"\frac{z}{ab}")
            .t2c(&colors)
            .build(&engine)
            .unwrap();
        let sorted = SingleStringTex::new(r"\frac{z}{ab}")
            .t2c(&colors)
            .organize_left_to_right(true)
            .build(&engine)
            .unwrap();
        let xs: Vec<_> = sorted
            .vmob
            .children()
            .iter()
            .map(|child| child.center_point()[0])
            .collect();
        assert!(xs.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(sorted.len(), ordinary.len());
        for (sub, child) in sorted.typeset.subs.iter().zip(sorted.vmob.children()) {
            let ordinal = ordinary
                .typeset
                .subs
                .iter()
                .position(|original| original == sub)
                .unwrap();
            assert_eq!(child.points(), ordinary.vmob.children()[ordinal].points());
            assert_eq!(
                child.style().fill_color,
                ordinary.vmob.children()[ordinal].style().fill_color
            );
        }
        let encoded = sorted
            .typeset
            .to_bytes()
            .expect("canonical reordered table");
        let decoded = Typeset::from_bytes(&encoded).expect("canonical round trip");
        assert_eq!(decoded.subs, sorted.typeset.subs);
        for (needle, color) in colors {
            let ordinal = sorted
                .occurrences(needle)
                .into_iter()
                .flatten()
                .next()
                .unwrap();
            assert_eq!(sorted.vmob.children()[ordinal].style().fill_color, color);
            assert_eq!(decoded.occurrences(needle), sorted.occurrences(needle));
        }
        let before = SingleStringTex::new(r"\frac{x}{x}").build(&engine).unwrap();
        let after = SingleStringTex::new(r"\frac{x}{x}")
            .organize_left_to_right(true)
            .build(&engine)
            .unwrap();
        let original_x: Vec<_> = before.occurrences("x").into_iter().flatten().collect();
        assert_eq!(original_x.len(), 2);
        assert_eq!(
            before.vmob.children()[original_x[0]].center_point()[0],
            before.vmob.children()[original_x[1]].center_point()[0],
        );
        let sorted_x: Vec<_> = after.typeset.subs.iter().filter(|sub| {
            matches!(sub.prim, Prim::Glyph(index) if after.typeset.layout.glyphs[index].ch == 'x')
        }).copied().collect();
        assert_eq!(
            sorted_x,
            original_x
                .iter()
                .map(|&index| before.typeset.subs[index])
                .collect::<Vec<_>>(),
            "equal horizontal centres preserve original emission order",
        );
    }

    #[test]
    fn preset_text_preserves_defaults_overrides_macros_and_flat_spans() {
        let engine = engine();
        let source = r"Area $\answer$";
        let preamble = r"\newcommand{\answer}{42}";
        let colors = [("Area", RED)];
        let preset = TexTextFromPresetString::from_preset(source, RED)
            .color(BLUE)
            .preamble(preamble)
            .t2c(&colors);
        assert_eq!(preset.get_tex(), source);
        let built = preset.build(&engine).expect("native preset");
        let ordinary = TexText::new(source)
            .style(text_style().color(BLUE))
            .preamble(preamble)
            .t2c(&colors)
            .build(&engine)
            .expect("same native text request");
        assert_eq!(dump_family(&built.vmob), dump_family(&ordinary.vmob));
        assert_eq!(
            built.typeset.to_bytes().unwrap(),
            ordinary.typeset.to_bytes().unwrap()
        );
        assert_eq!(built.vmob.style().fill_color, BLUE);
        assert_eq!(built.vmob.children().len(), built.len());
        assert!(
            built
                .vmob
                .children()
                .iter()
                .all(|glyph| glyph.children().is_empty())
        );
        for ordinal in built.occurrences("Area").into_iter().flatten() {
            assert_eq!(built.vmob.children()[ordinal].style().fill_color, RED);
        }
        assert!(
            TexTextFromPresetString::default()
                .build(&engine)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn legacy_constructors_refuse_invalid_parameters_before_layout() {
        let engine = engine();
        for value in [f64::NAN, f64::INFINITY, -1.0, 0.0] {
            assert!(matches!(
                SingleStringTex::new(r"\bad")
                    .font_size(value)
                    .build(&engine),
                Err(TexMobjectError::InvalidParameter {
                    name: "font_size",
                    ..
                })
            ));
            assert!(matches!(
                TexTextFromPresetString::new(r"\bad")
                    .font_size_for_unit_height(value)
                    .build(&engine),
                Err(TexMobjectError::InvalidParameter {
                    name: "font_size_for_unit_height",
                    ..
                })
            ));
        }
        for value in [f64::NAN, f64::INFINITY, -1.0] {
            assert!(matches!(
                SingleStringTex::new(r"\bad").height(value).build(&engine),
                Err(TexMobjectError::InvalidParameter { name: "height", .. })
            ));
        }
        let oversized = " ".repeat(fmn_tex::TEX_PREAMBLE_SOURCE_MAX_BYTES + 1);
        assert!(matches!(
            SingleStringTex::new(&oversized).build(&engine),
            Err(TexMobjectError::InvalidParameter { name: "source", .. })
        ));
        let expanding = "{".repeat(fmn_tex::TEX_PREAMBLE_SOURCE_MAX_BYTES / 2 + 1);
        assert!(matches!(
            SingleStringTex::new(&expanding).build(&engine),
            Err(TexMobjectError::InvalidParameter { name: "source", .. })
        ));
        for builder in [
            SingleStringTex::new("x").height(f64::MAX),
            SingleStringTex::new("x").font_size(f64::MAX),
            SingleStringTex::new("x").font_size(f64::from_bits(1)),
            SingleStringTex::new("x").font_size_for_unit_height(f64::MIN_POSITIVE),
        ] {
            assert!(matches!(
                builder.build(&engine),
                Err(TexMobjectError::InvalidParameter { .. })
            ));
        }
        assert!(matches!(
            TexTextFromPresetString::new("x")
                .font_size(f64::MAX)
                .build(&engine),
            Err(TexMobjectError::InvalidParameter { .. })
        ));
        assert!(matches!(
            OldTexText::new(&["x"]).font_size(f64::MAX).build(&engine),
            Err(TexMobjectError::InvalidParameter { .. })
        ));
    }

    #[test]
    fn old_tex_text_preserves_grouped_prose_and_single_empty_argument() {
        let engine = engine();
        let colors = [("$x^2$", BLUE)];
        let built = OldTexText::new(&["Area", "$x^2$"])
            .arg_separator(" ")
            .t2c(&colors)
            .build(&engine)
            .unwrap();
        assert_eq!(built.tex_strings, ["Area", "$x^2$"]);
        assert_eq!(built.vmob.children().len(), 2);
        assert_eq!(built.vmob.children()[0].children().len(), 4);
        assert_eq!(built.vmob.children()[1].style().fill_color, BLUE);
        let math = OldTexText::new(&["x^2"])
            .math_mode(true)
            .build(&engine)
            .unwrap();
        let ordinary = OldTex::new(&["x^2"]).build(&engine).unwrap();
        assert_eq!(
            math.typeset.to_bytes().unwrap(),
            ordinary.typeset.to_bytes().unwrap()
        );
        for source in ["", " ", r"\quad"] {
            let empty = OldTex::new(&[source]).build(&engine).unwrap();
            assert_eq!(empty.tex_strings, [source.trim()]);
            assert_eq!(empty.vmob.children().len(), 1);
            assert!(empty.vmob.children()[0].children().is_empty());
        }
        let multiple = OldTexText::new(&["", "text", " "]).build(&engine).unwrap();
        assert_eq!(multiple.tex_strings, ["text"]);
        assert!(
            OldTexText::new(&[])
                .build(&engine)
                .unwrap()
                .vmob
                .children()
                .is_empty()
        );
    }

    #[test]
    fn grouped_tex_text_aligns_lines_without_changing_isolated_parts() {
        let engine = engine();
        let source = r"Discrete\\Fourier\\Transform";
        for align in [LineAlign::Left, LineAlign::Center, LineAlign::Right] {
            let grouped = OldTexText::new(&[source])
                .isolate(&["D", "F", "T"])
                .line_align(align)
                .build(&engine)
                .unwrap();
            let flat = TexText::new(source)
                .line_align(align)
                .build(&engine)
                .unwrap();
            assert_eq!(
                grouped.typeset.to_bytes().unwrap(),
                flat.typeset.to_bytes().unwrap()
            );
            assert_eq!(
                grouped.tex_strings,
                ["D", r"iscrete\\", "F", r"ourier\\", "T", "ransform"]
            );
            for initial in ["D", "F", "T"] {
                let i = grouped.part_by_tex(initial).unwrap();
                assert_eq!(grouped.vmob.children()[i].children().len(), 1);
            }
        }
        let math = OldTexText::new(&["a", "+", "b"]).math_mode(true);
        assert_eq!(
            math.clone()
                .line_align(LineAlign::Right)
                .build(&engine)
                .unwrap()
                .typeset
                .layout,
            math.build(&engine).unwrap().typeset.layout,
        );
    }

    #[test]
    fn modern_tex_arguments_select_in_context_without_reordering_children() {
        let engine = engine();
        // The Shadows scene splits an infix fraction across positional
        // arguments. The second x must address a different glyph.
        let parts = ["  P(", "x", ")", "=", "{x", r"\over", "y}  "];
        let colors = [("x", BLUE)];
        let request = Tex::from_parts(&parts).t2c(&colors);
        let (built, groups) = request.build_with_argument_groups(&engine).unwrap();
        assert_eq!(
            dump_family(&built.vmob),
            dump_family(&request.build(&engine).unwrap().vmob)
        );
        let flat = Tex::new(r"P( x ) = {x \over y}")
            .t2c(&colors)
            .build(&engine)
            .unwrap();
        assert_eq!(
            built.typeset.to_bytes().unwrap(),
            flat.typeset.to_bytes().unwrap()
        );
        assert_eq!(dump_family(&built.vmob), dump_family(&flat.vmob));
        assert_eq!(groups.len(), parts.len());
        assert_eq!(groups[1], built.occurrences("x")[0]);
        assert_eq!(groups[4], built.occurrences("x")[1]);
        assert_eq!(groups[5], built.occurrences(r"\over")[0]);
        assert!(matches!(
            built.typeset.subs[groups[5][0]].prim,
            Prim::Rule(_)
        ));
        let mut selected: Vec<_> = groups.into_iter().flatten().collect();
        selected.sort_unstable();
        assert_eq!(selected, (0..built.len()).collect::<Vec<_>>());
    }

    #[test]
    fn modern_textext_arguments_preserve_byte_offsets_empty_parts_and_mode() {
        let engine = engine();
        let parts = ["", "  café", "", "$x$", r"\\", "café  ", ""];
        let (built, groups) = TexText::from_parts(&parts)
            .line_align(LineAlign::Right)
            .build_with_argument_groups(&engine)
            .unwrap();
        let source = r"café  $x$ \\ café";
        assert_eq!(built.typeset.source, source);
        assert_eq!(
            dump_family(&built.vmob),
            dump_family(
                &TexText::new(source)
                    .line_align(LineAlign::Right)
                    .build(&engine)
                    .unwrap()
                    .vmob
            )
        );
        assert_eq!(groups[1], built.occurrences("café")[0]);
        assert_eq!(groups[5], built.occurrences("café")[1]);
        assert_eq!(groups[3], built.occurrences("x")[0]);
        for index in [0, 2, 4, 6] {
            assert!(groups[index].is_empty());
        }
        for parts in [&[][..], &[" ", ""][..]] {
            let (built, groups) = Tex::from_parts(parts)
                .build_with_argument_groups(&engine)
                .unwrap();
            assert_eq!(built.typeset.source, r"\\");
            assert!(built.is_empty());
            assert_eq!(groups, vec![Vec::<usize>::new(); parts.len()]);
        }
        let long = "x".repeat(fmn_tex::TEX_PREAMBLE_SOURCE_MAX_BYTES);
        assert!(matches!(
            Tex::from_parts(&[&long, "x"]).build(&engine),
            Err(TexMobjectError::InvalidParameter { name: "source", .. })
        ));
    }

    #[test]
    fn old_tex_groups_primitives_by_argument() {
        let engine = engine();
        let old = OldTex::new(&["a^2", "+", "b^2"])
            .build(&engine)
            .expect("typesets");
        assert_eq!(old.tex_strings, ["a^2", "+", "b^2"]);
        let sizes: Vec<usize> = old
            .vmob
            .children()
            .iter()
            .map(|g| g.children().len())
            .collect();
        assert_eq!(sizes, [2, 1, 2]);
        // Every primitive of the joined typeset lands in exactly one group,
        // and the groups read left to right.
        assert_eq!(sizes.iter().sum::<usize>(), old.typeset.subs.len());
        let xs: Vec<f64> = old
            .vmob
            .children()
            .iter()
            .map(|g| g.center_point()[0])
            .collect();
        assert!(xs[0] < xs[1] && xs[1] < xs[2], "{xs:?}");
        assert_eq!(old.parts_by_tex("2", true), [0, 2]);
        assert_eq!(old.part_by_tex("+"), Some(1));
        assert!(old.parts_by_tex("a", false).is_empty());

        // One argument is one group of everything.
        let single = OldTex::new(&[r"\frac{1}{2}"])
            .build(&engine)
            .expect("typesets");
        assert_eq!(single.vmob.children().len(), 1);
        assert_eq!(
            single.vmob.children()[0].children().len(),
            single.typeset.subs.len()
        );
    }

    #[test]
    fn old_tex_isolates_and_colours_substrings() {
        let engine = engine();
        let t2c = [("y", RED)];
        let old = OldTex::new(&["x + y = z"])
            .isolate(&["="])
            .t2c(&t2c)
            .build(&engine)
            .expect("typesets");
        assert_eq!(old.tex_strings, ["x +", "y", "=", "z"]);
        let y = &old.vmob.children()[1];
        assert_eq!(y.style().fill_color, RED);
        assert!(
            y.children()
                .iter()
                .all(|glyph| glyph.style().fill_color == RED)
        );
        assert_ne!(old.vmob.children()[0].style().fill_color, RED);
        // Text mainland, with a separator between arguments.
        let text = OldTex::text(&["Hello", "world"])
            .arg_separator(" ")
            .build(&engine)
            .expect("typesets");
        assert_eq!(text.tex_strings, ["Hello", "world"]);
        assert_eq!(text.vmob.children()[0].children().len(), 5);
        assert_eq!(text.vmob.children()[1].children().len(), 5);
        // Added to a stage it stands centred, as the Reference's does.
        let mut stage = Stage::new();
        let mob = stage.add(text);
        let [x, y, _] = stage.get_center(mob);
        assert!(x.abs() < 1e-6 && y.abs() < 1e-6);
    }

    /// The Reference centres every Tex/TexText/Text at construction; a built
    /// mobject added to a stage stands there too, while the layout-space
    /// `vmob` keeps the baseline origin for composite builders.
    #[test]
    fn added_typeset_mobjects_are_centred_like_the_reference() {
        let engine = engine();
        let book = crate::FontBook::bundled().expect("bundled faces");
        let mut stage = Stage::new();
        let tex = Tex::new(r"\sum_{n=1}^{\infty} \frac{1}{n^2}")
            .build(&engine)
            .expect("typesets");
        let layout_center = tex.vmob.center_point();
        assert!(
            layout_center[0].abs() > 0.1,
            "layout space is baseline-anchored"
        );
        let text = crate::text::Text::new("Hello world")
            .build(&book)
            .expect("lays out");
        let textext = TexText::new(r"area $\pi r^2$")
            .build(&engine)
            .expect("typesets");
        for mob in [stage.add(tex), stage.add(text), stage.add(textext)] {
            let [x, y, _] = stage.get_center(mob);
            assert!(x.abs() < 1e-6 && y.abs() < 1e-6, "centre ({x}, {y})");
        }
    }

    /// The deterministic golden format: one line per point of the
    /// family's whole point runs, fixed six decimals (the convention of
    /// fmd-math's `canonical_dump`).
    fn dump_family(vmob: &VMobject) -> String {
        let mut out = String::new();
        dump_one(vmob, &mut out);
        for child in vmob.children() {
            dump_one(child, &mut out);
        }
        out
    }

    fn dump_one(vmob: &VMobject, out: &mut String) {
        for p in vmob.points() {
            out.push_str(&format!("{:.6} {:.6} {:.6}\n", p[0], p[1], p[2]));
        }
    }

    #[test]
    fn one_child_per_sub_with_the_span_map_intact() {
        let m = Tex::new(r"\frac{a}{b}").build(&engine()).expect("builds");
        assert_eq!(m.vmob.children().len(), m.typeset.subs.len());
        // Every sub is exactly one child, in order; 'a' and 'b' select
        // single children by source identity.
        // 'a' also appears inside "\frac" itself; the containment
        // semantics select nothing for that occurrence (the command's
        // primitives carry the command's whole span), so keep the
        // non-empty selections.
        for (needle, ch) in [("a", 'a'), ("b", 'b')] {
            let occ = m.occurrences(needle);
            let selected: Vec<&Vec<usize>> = occ.iter().filter(|o| !o.is_empty()).collect();
            assert_eq!(selected.len(), 1, "one selecting occurrence of {needle:?}");
            assert_eq!(selected[0].len(), 1, "one glyph for {needle:?}");
            let ord = selected[0][0];
            assert!(
                matches!(m.typeset.subs[ord].prim, fmn_tex::Prim::Glyph(g)
                    if m.typeset.layout.glyphs[g].ch == ch),
                "{needle:?} should be a glyph for {ch:?}, got {:?}",
                m.typeset.subs[ord].prim
            );
            assert!(!m.vmob.children()[ord].points().is_empty());
        }
        // "\frac" itself is not matched by a containment query for "a".
        assert_eq!(m.occurrences("frac").len(), 1);
    }

    #[test]
    fn a_fraction_rule_is_a_rectangle_child() {
        let m = Tex::new(r"\frac{a}{b}").build(&engine()).expect("builds");
        let (rule_ord, r) = m
            .typeset
            .subs
            .iter()
            .enumerate()
            .find_map(|(i, s)| match s.prim {
                Prim::Rule(r) => Some((i, r)),
                _ => None,
            })
            .expect("a fraction has a rule");
        let rule = &m.typeset.layout.rules[r];
        let child = &m.vmob.children()[rule_ord];
        let (min, max) = child.extent().expect("has extent");
        // The child is the rule's rectangle at the calibrated scale, the
        // one build computes.
        let scale = calibrate(
            &engine(),
            DEFAULT_FONT_SIZE,
            DEFAULT_FONT_SIZE_FOR_UNIT_HEIGHT,
        )
        .expect("calibrates");
        assert!((min[0] - rule.x * scale).abs() < 1e-9);
        assert!((max[0] - (rule.x + rule.width) * scale).abs() < 1e-9);
        assert!((min[1] - rule.y * scale).abs() < 1e-9);
        assert!((max[1] - (rule.y + rule.height) * scale).abs() < 1e-9);
        let path = child.path().expect("a valid path");
        assert!(path.is_closed(), "a rule rectangle is closed");
    }

    #[test]
    fn an_overbrace_is_cmex_pieces_and_fill_rules() {
        // Since franken_markdown 2f1e00c, fmd-math sets \overbrace as
        // LaTeX's \upbracefill: four cmex10 brace pieces, joined by two rules
        // that fill the rest of the base's width. A base no wider than the
        // pieces ships no rules. Nothing is drawn as a path.
        let count = |source: &str| {
            let m = Tex::new(source).build(&engine()).expect("builds");
            let (mut glyphs, mut rules, mut paths) = (0, 0, 0);
            for sub in &m.typeset.subs {
                match sub.prim {
                    Prim::Glyph(_) => glyphs += 1,
                    Prim::Rule(_) => rules += 1,
                    Prim::Path(_) => paths += 1,
                }
            }
            (glyphs, rules, paths)
        };
        let (glyphs, rules, paths) = count(r"\overbrace{abc}");
        assert_eq!((glyphs, paths), (3 + 4, 0), "three letters and four pieces");
        assert!(rules == 0 || rules == 2, "the fill ships as a rule pair");
        assert_eq!(
            count(r"\overbrace{abcdefghijklmnop}"),
            (16 + 4, 2, 0),
            "a wide base is filled by two rules"
        );
    }

    #[test]
    fn t2c_colors_by_source_identity() {
        let t2c = [("x", RED), ("y", BLUE)];
        let m = Tex::new("x+y").t2c(&t2c).build(&engine()).expect("builds");
        let x = &m.occurrences("x")[0];
        let y = &m.occurrences("y")[0];
        let plus = &m.occurrences("+")[0];
        for &ord in x {
            assert_eq!(m.vmob.children()[ord].style().fill_color, RED);
        }
        for &ord in y {
            assert_eq!(m.vmob.children()[ord].style().fill_color, BLUE);
        }
        for &ord in plus {
            assert_eq!(
                m.vmob.children()[ord].style().fill_color,
                fmn_core::constants::WHITE
            );
        }
    }

    /// fm-tex-color-silent-i0p2: the source's own `\color` fills its glyphs
    /// over the base style, with TeX's group scoping, and `tex_to_color_map`
    /// still wins on top. The span map keeps finding the source characters.
    #[test]
    fn tex_color_declarations_fill_their_glyphs_beneath_t2c() {
        let engine = engine();
        let fill = |m: &TexMobject, needle: &str| -> Vec<Srgb> {
            m.occurrences(needle)
                .concat()
                .into_iter()
                .map(|ord| m.vmob.children()[ord].style().fill_color)
                .collect()
        };
        // xcolor's own red and orange, not manim's RED (#FC6255).
        let red = Srgb {
            r: 1.0,
            g: 0.0,
            b: 0.0,
        };
        let orange = Srgb {
            r: 1.0,
            g: 0.5,
            b: 0.0,
        };
        let m = Tex::new(r"{\color{orange} x} + \textcolor{red}{y} = z")
            .build(&engine)
            .expect("builds");
        assert_eq!(fill(&m, "x"), [orange]);
        assert_eq!(fill(&m, "y"), [red]);
        assert_eq!(fill(&m, "+"), [fmn_core::constants::WHITE]);
        assert_eq!(fill(&m, "z"), [fmn_core::constants::WHITE]);
        // A declaration runs to the end of its group: x, + and y alike.
        let m = Tex::new(r"\color{red} x + y")
            .build(&engine)
            .expect("builds");
        assert!(
            m.vmob
                .children()
                .iter()
                .all(|c| c.style().fill_color == red)
        );
        // tex_to_color_map over \color.
        let t2c = [("y", BLUE)];
        let m = Tex::new(r"\color{red} x + y")
            .t2c(&t2c)
            .build(&engine)
            .expect("builds");
        assert_eq!(fill(&m, "x"), [red]);
        assert_eq!(fill(&m, "y"), [BLUE]);
    }

    #[test]
    fn the_tex_style_is_the_text_style() {
        let m = Tex::new("x").build(&engine()).expect("builds");
        for child in m.vmob.children() {
            let s = child.style();
            assert_eq!(s.stroke_width, 0.0);
            assert_eq!(s.fill_opacity, 1.0);
            assert_eq!(s.fill_border_width, 0.5);
        }
    }

    /// The calibration surface is the text "0", as the Reference's
    /// `latex_to_svg("0")` is: it stands exactly `font_size / fsuh` tall. A
    /// math "0" is cmr10's (family 0, fm-8zy2), whose ink is within 1e-3
    /// of CM Unicode's, as the Reference's `Tex("0")` (cmr10) differs from its
    /// calibration digit (T1 ecrm).
    #[test]
    fn the_calibration_makes_a_digit_font_size_over_fsuh_tall() {
        let engine = engine();
        for font_size in [48.0, 96.0] {
            let want = font_size / DEFAULT_FONT_SIZE_FOR_UNIT_HEIGHT;
            let height = |vmob: &VMobject| {
                let (min, max) = vmob.children()[0].extent().expect("has extent");
                max[1] - min[1]
            };
            let text = TexText::new("0")
                .font_size(font_size)
                .build(&engine)
                .expect("builds");
            assert!(
                (height(&text.vmob) - want).abs() < 1e-9,
                "font_size {font_size}: text \"0\" height {} != {want}",
                height(&text.vmob)
            );
            let math = Tex::new("0")
                .font_size(font_size)
                .build(&engine)
                .expect("builds");
            let ratio = height(&math.vmob) / want;
            assert!(
                (ratio - 1.0).abs() < 1e-3,
                "font_size {font_size}: math \"0\" height ratio {ratio}"
            );
        }
    }

    #[test]
    fn display_style_changes_the_layout() {
        let engine = engine();
        let text = Tex::new(r"\frac{a}{b}")
            .math_style(MathStyle::Text)
            .build(&engine)
            .expect("builds");
        let display = Tex::new(r"\frac{a}{b}")
            .display()
            .build(&engine)
            .expect("builds");
        let extent = |m: &TexMobject| {
            let (min, max) = m.vmob.extent().expect("has extent");
            max[1] - min[1]
        };
        assert!(
            extent(&display) > extent(&text),
            "display fractions are taller: {} vs {}",
            extent(&display),
            extent(&text)
        );
    }

    /// A display fraction sets its numerator in text style, at full size;
    /// a text-style fraction drops it to script size (fm-tex-display-style-nclg).
    #[test]
    fn display_fraction_numerators_are_text_size() {
        let engine = engine();
        let height = |m: &VMobject| {
            let (min, max) = m.extent().expect("has extent");
            max[1] - min[1]
        };
        let digit = height(&Tex::new("1").build(&engine).expect("builds").vmob);
        let numerator = |style: MathStyle| {
            let tex = Tex::new(r"\frac{1}{2}")
                .math_style(style)
                .build(&engine)
                .expect("builds");
            let ordinal = tex.occurrences("1")[0][0];
            height(&tex.vmob.children()[ordinal]) / digit
        };
        let display = numerator(MathStyle::Display);
        assert!(display >= 0.9, "display numerator is {display} of a digit");
        let text = numerator(MathStyle::Text);
        assert!(text < 0.8, "text-style numerator is {text} of a digit");
    }

    /// A display `\int` takes cmex10's display-size glyph, twice the text
    /// one, as the Reference measures (1.082 vs 0.541 tall); `\sum` keeps
    /// its 1.4 (fm-tex-display-style-nclg, franken_markdown 68fe29b).
    #[test]
    fn display_integrals_use_the_display_size_glyph() {
        let engine = engine();
        let height = |source: &str, style: MathStyle| {
            let tex = Tex::new(source)
                .math_style(style)
                .build(&engine)
                .expect("builds");
            let (min, max) = tex.vmob.extent().expect("has extent");
            max[1] - min[1]
        };
        let integral = height(r"\int", MathStyle::Display) / height(r"\int", MathStyle::Text);
        assert!(
            (integral - 2.0).abs() < 1e-6,
            "display/text integral {integral}"
        );
        let sum = height(r"\sum", MathStyle::Display) / height(r"\sum", MathStyle::Text);
        assert!((sum - 1.4).abs() < 1e-6, "display/text sum {sum}");
    }

    /// `TexText`'s `$…$` islands are inline (text-style) mathematics, as in
    /// LaTeX prose: the display default of `Tex` must not leak into them.
    #[test]
    fn textext_math_islands_stay_text_style() {
        let engine = engine();
        let height = |m: &TexMobject| {
            let (min, max) = m.vmob.extent().expect("has extent");
            max[1] - min[1]
        };
        let island = TexText::new(r"$\frac{1}{2}$")
            .build(&engine)
            .expect("builds");
        let inline = Tex::new(r"\frac{1}{2}")
            .math_style(MathStyle::Text)
            .build(&engine)
            .expect("builds");
        let display = Tex::new(r"\frac{1}{2}").build(&engine).expect("builds");
        assert!(
            (height(&island) - height(&inline)).abs() < 1e-9,
            "island {} vs inline {}",
            height(&island),
            height(&inline)
        );
        assert!(height(&display) > 1.3 * height(&island));
    }

    /// The Reference typesets every `Tex` inside `align*`, i.e. display
    /// math (fm-tex-display-style-nclg): the default must be display style,
    /// so big-operator limits stack and fractions take display size.
    #[test]
    fn the_default_is_the_references_display_style() {
        let engine = engine();
        let height = |m: &TexMobject| {
            let (min, max) = m.vmob.extent().expect("has extent");
            max[1] - min[1]
        };
        let source = r"\sum_{n=1}^{N} \frac{1}{n^2}";
        let default = Tex::new(source).build(&engine).expect("builds");
        let display = Tex::new(source).display().build(&engine).expect("builds");
        let text = Tex::new(source)
            .math_style(MathStyle::Text)
            .build(&engine)
            .expect("builds");
        assert_eq!(dump_family(&default.vmob), dump_family(&display.vmob));
        // Reference (6199a00d, TeX Live 2025): 1.413 tall in display style;
        // the text-style layout is under half that.
        assert!(
            height(&default) > 1.8 * height(&text),
            "display {} vs text {}",
            height(&default),
            height(&text)
        );
        // Limits stack: the lower limit is centred on the summation sign
        // (TeX centres limits on the operator) and lies entirely below it.
        let sigma = default
            .typeset
            .subs
            .iter()
            .position(|sub| {
                matches!(sub.prim, Prim::Glyph(g) if default.typeset.layout.glyphs[g].ch == '∑')
            })
            .expect("a summation glyph");
        let (sigma_min, sigma_max) = default.vmob.children()[sigma]
            .extent()
            .expect("sigma extent");
        let lower = default.occurrences("n=1");
        let lower: Vec<usize> = lower.into_iter().flatten().collect();
        assert!(!lower.is_empty(), "the lower limit selects glyphs");
        let (mut left, mut right) = (f64::INFINITY, f64::NEG_INFINITY);
        for ord in lower {
            let (min, max) = default.vmob.children()[ord].extent().expect("limit extent");
            assert!(
                max[1] < sigma_min[1],
                "lower-limit glyph not below the sign"
            );
            left = left.min(min[0]);
            right = right.max(max[0]);
        }
        let limit_centre = 0.5 * (left + right);
        let sign_centre = 0.5 * (sigma_min[0] + sigma_max[0]);
        assert!(
            (limit_centre - sign_centre).abs() < 0.03,
            "lower limit centred at {limit_centre}, sign at {sign_centre}"
        );
    }

    #[test]
    fn an_unsupported_construct_is_the_named_tier_tagged_error() {
        // The pending tier-2 example advances as constructs graduate (fm-j5t).
        let err = Tex::new(r"\dx").build(&engine()).expect_err("fails");
        assert!(
            matches!(&err, TexMobjectError::Tex(TexError::Math(_))),
            "expected a math error, got {err:?}"
        );
        // TexMobjectError's Display delegates to the MathError verbatim.
        let what = err.to_string();
        assert!(what.contains("\\dx"), "names the construct: {what}");
        assert!(what.contains("tier"), "carries the tier tag: {what}");
    }

    #[test]
    fn an_unmapped_char_is_the_named_error() {
        let err = Tex::new("x 🦀 y").build(&engine()).expect_err("fails");
        assert!(
            matches!(&err, TexMobjectError::Tex(TexError::Math(_))),
            "expected a math error, got {err:?}"
        );
        let what = err.to_string();
        assert!(what.contains('🦀'), "names the char: {what}");
    }

    #[test]
    fn textext_mixes_prose_and_math_islands() {
        let m = TexText::new("a $b$ c").build(&engine()).expect("builds");
        assert_eq!(m.vmob.children().len(), m.typeset.subs.len());
        // The island glyph is found by source identity.
        let occ = m.occurrences("b");
        assert_eq!(occ.len(), 1);
        assert!(!m.vmob.children()[occ[0][0]].points().is_empty());
    }

    #[test]
    fn resolve_prim_names_a_bad_index() {
        let engine = engine();
        let m = Tex::new("x").build(&engine).expect("builds");
        let err = engine
            .resolve_prim(&m.typeset, Prim::Glyph(999))
            .expect_err("out of range");
        assert!(
            matches!(&err, TexError::BadPrim { .. }),
            "expected BadPrim, got {err:?}"
        );
        let what = err.to_string();
        assert!(what.contains("999"), "names the index: {what}");
    }

    #[test]
    fn the_family_enters_the_arena_as_a_family() {
        let mut stage = Stage::new();
        let m = Tex::new("xy").build(&engine()).expect("builds");
        let n = m.vmob.children().len();
        let mob = stage.add(m.vmob);
        assert_eq!(stage.family(mob).len(), n + 1);
    }

    /// Golden maintenance: `cargo test -p fmn-library -- --ignored
    /// regenerate_tex_goldens` rewrites the golden files after a
    /// deliberate fmd-math / fmd-font pin move. The regenerated files
    /// are review material — never regenerate casually.
    #[test]
    #[ignore]
    fn regenerate_tex_goldens() {
        let engine = engine();
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/goldens");
        std::fs::create_dir_all(dir).expect("goldens dir");
        let zero = Tex::new("0").build(&engine).expect("builds");
        std::fs::write(format!("{dir}/tex_zero.txt"), dump_family(&zero.vmob))
            .expect("write tex_zero");
        let island = TexText::new("a $b$").build(&engine).expect("builds");
        std::fs::write(
            format!("{dir}/textext_island.txt"),
            dump_family(&island.vmob),
        )
        .expect("write textext_island");
    }

    #[test]
    fn tex_zero_golden() {
        let m = Tex::new("0").build(&engine()).expect("builds");
        assert_eq!(m.vmob.children().len(), 1);
        let dump = dump_family(&m.vmob);
        let expected = include_str!("../tests/goldens/tex_zero.txt");
        assert_eq!(
            dump, expected,
            "golden drift (see tests/goldens/tex_zero.txt)"
        );
    }

    /// Every glyph contour stays one closed subpath through fm-hc78's
    /// orientation. The converted CM faces carry quadratics whose control
    /// point is their end anchor (the script y, calligraphic F, cmr's tilde,
    /// cmmi's star, a script ν and Γ), and a plain reversal turned each into
    /// a break mid-contour, filled as two runs closed by chords (fm-7lzd).
    #[test]
    fn oriented_glyph_contours_stay_closed() {
        let engine = engine();
        let sources = [
            r"x^y",
            r"\mathcal{F}",
            r"\tilde{x}",
            r"\star",
            r"e^{\nu}",
            r"\Gamma^{\Gamma}",
        ];
        for source in sources {
            let m = Tex::new(source).build(&engine).expect("builds");
            for (part, glyph) in m.vmob.children().iter().enumerate() {
                let mut path = QuadPath::new();
                path.set_points(glyph.points().to_vec())
                    .expect("a quad path");
                for run in path.subpaths() {
                    assert_eq!(
                        run[0],
                        run[run.len() - 1],
                        "{source} part {part}: an open subpath"
                    );
                }
            }
        }
    }

    /// The Reference's TexText default is `alignment="\centering"`: each
    /// `\\`-split line centers on the widest. `line_align(Left)` keeps
    /// fmd-math's flush-left block.
    #[test]
    fn textext_centers_its_lines_by_default() {
        let line_centers = |m: &TexMobject| {
            let mut lines: Vec<(f64, f64, f64)> = Vec::new();
            for glyph in m.vmob.children() {
                let xs = glyph.points().iter().map(|p| p[0]);
                let (lo, hi) = xs.fold((f64::MAX, f64::MIN), |(l, h), x| (l.min(x), h.max(x)));
                let y =
                    glyph.points().iter().map(|p| p[1]).sum::<f64>() / glyph.points().len() as f64;
                match lines.iter_mut().find(|line| (line.2 - y).abs() < 0.2) {
                    Some(line) => {
                        line.0 = line.0.min(lo);
                        line.1 = line.1.max(hi);
                    }
                    None => lines.push((lo, hi, y)),
                }
            }
            lines
                .iter()
                .map(|(lo, hi, _)| (lo + hi) / 2.0)
                .collect::<Vec<_>>()
        };
        // One glyph on both lines, so side bearings cancel: the center
        // environment centers boxes, not ink.
        // Spaces around `\\` do not move a line: LaTeX's `\\` unskips the
        // space before it and swallows the space after it (fmd-math
        // e911be2a, UPSTREAM_LEDGER row 15).
        for source in [r"aaaa\\aa", r"aaaa \\aa", r"aaaa\\ aa", r"aaaa \\ aa"] {
            let centered = TexText::new(source).build(&engine()).expect("builds");
            let centers = line_centers(&centered);
            assert_eq!(centers.len(), 2, "{source}");
            assert!(
                (centers[0] - centers[1]).abs() < 1e-3,
                "{source}: {centers:?}"
            );
        }
        let flush = TexText::new(r"aaaa\\aa")
            .line_align(LineAlign::Left)
            .build(&engine())
            .expect("builds");
        let centers = line_centers(&flush);
        assert!((centers[0] - centers[1]).abs() > 0.1, "{centers:?}");
    }

    #[test]
    fn textext_island_golden() {
        let m = TexText::new("a $b$").build(&engine()).expect("builds");
        let dump = dump_family(&m.vmob);
        let expected = include_str!("../tests/goldens/textext_island.txt");
        assert_eq!(
            dump, expected,
            "golden drift (see tests/goldens/textext_island.txt)"
        );
    }
}
