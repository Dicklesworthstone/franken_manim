//! Text layout (§11.2): line breaking with manim's width semantics —
//! greedy by default, least-badness (the Knuth–Plass criterion over the
//! same break points) as an explicit option, never a silent default —
//! then alignment/justification/indent/line-spacing, producing positioned
//! glyphs with submobject indices matching the Reference's
//! `StringMobject` conventions (non-whitespace glyphs, in order).
//!
//! Units are ems of the base size; y-up; the first line's baseline is 0.

use crate::error::TextError;
use crate::font::{FontBook, glyph_metrics};
use crate::shape::{FaceSel, ShapedItem};
use fmn_core::color::Srgb;

/// Line-breaking algorithm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LineBreaker {
    /// Fill each line as far as it fits — manim's semantics, the default.
    #[default]
    Greedy,
    /// Minimize the sum of squared per-line slack over the same break
    /// points (the Knuth–Plass criterion on word boundaries). An explicit
    /// option, never the silent default.
    LeastBadness,
}

/// Horizontal alignment within the measure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Align {
    /// Left (the Reference's default).
    #[default]
    Left,
    /// Centered.
    Center,
    /// Right.
    Right,
}

/// A text-layout request.
#[derive(Clone, Debug)]
pub struct TextRequest<'a> {
    /// The source text.
    pub text: &'a str,
    /// Parse the markup tag set (`MarkupText`) instead of plain `Text`.
    pub markup: bool,
    /// Ligatures from the bundled faces (off by default — the familiar
    /// manim look).
    pub ligatures: bool,
    /// Wrap to this measure, in ems (None: only explicit line endings break lines).
    pub width: Option<f64>,
    /// Which breaker (only meaningful with a width).
    pub breaker: LineBreaker,
    /// Alignment.
    pub align: Align,
    /// Justify (stretch interword spaces to the measure; last line and
    /// single-word lines stay natural).
    pub justify: bool,
    /// First-line indent, ems.
    pub indent: f64,
    /// Line-spacing factor over the 1.2 em default baseline distance.
    pub line_spacing: f64,
    /// The `t2c`-family maps.
    pub maps: crate::maps::StyleMaps<'a>,
    /// Positional per-character overrides (fm-u8y): index-aligned with the
    /// source's `chars()`, applied after the maps. The wire the Code
    /// mobject's token spans ride — positional, so substrings inside
    /// identifiers can never bleed.
    pub overrides: crate::maps::CharOverrides<'a>,
}

impl<'a> TextRequest<'a> {
    /// A plain-text request with the Reference's defaults.
    #[must_use]
    pub fn plain(text: &'a str) -> Self {
        Self {
            text,
            markup: false,
            ligatures: false,
            width: None,
            breaker: LineBreaker::Greedy,
            align: Align::Left,
            justify: false,
            indent: 0.0,
            line_spacing: 1.0,
            maps: crate::maps::StyleMaps::default(),
            overrides: &[],
        }
    }

    /// A markup request with the Reference's defaults.
    #[must_use]
    pub fn markup(text: &'a str) -> Self {
        Self {
            markup: true,
            ..Self::plain(text)
        }
    }
}

/// The default baseline-to-baseline distance, ems (× `line_spacing`).
pub const BASELINE_SKIP: f64 = 1.2;

/// A positioned glyph.
#[derive(Clone, Debug, PartialEq)]
pub struct PlacedTextGlyph {
    /// The face it renders from.
    pub face: FaceSel,
    /// Glyph id.
    pub gid: u16,
    /// The (first) character it renders.
    pub ch: char,
    /// Left edge of the glyph origin, ems.
    pub x: f64,
    /// Baseline position, ems, y-up (line baselines descend from 0).
    pub y: f64,
    /// Size factor.
    pub size: f64,
    /// Source byte span.
    pub span: (usize, usize),
    /// First covered character index.
    pub char_index: usize,
    /// Covered character count (ligatures > 1).
    pub cluster_len: usize,
    /// Submobject ordinal — the `Text[i]` surface (non-whitespace glyphs
    /// in order, exactly the Reference's convention).
    pub submobject_index: usize,
    /// Which line the glyph sits on.
    pub line: usize,
    /// Resolved fill, if any.
    pub fill: Option<Srgb>,
}

/// An underline/strikethrough decoration rectangle.
#[derive(Clone, Debug, PartialEq)]
pub struct Decoration {
    /// Left edge, ems.
    pub x: f64,
    /// Bottom edge, ems, y-up.
    pub y: f64,
    /// Width, ems.
    pub width: f64,
    /// Thickness, ems.
    pub height: f64,
    /// Source byte span of the decorated range.
    pub span: (usize, usize),
    /// Fill, if the decorated text carried one.
    pub fill: Option<Srgb>,
}

/// One laid-out line.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    /// Baseline y, ems (0 for the first line; signed break spacing can
    /// move subsequent lines above an earlier baseline).
    pub baseline: f64,
    /// Natural width after alignment/justification, ems.
    pub width: f64,
    /// Range into [`TextLayout::glyphs`].
    pub glyphs: (usize, usize),
}

/// The laid-out text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextLayout {
    /// Every glyph, positioned, in reading order.
    pub glyphs: Vec<PlacedTextGlyph>,
    /// Underline/strikethrough rectangles.
    pub decorations: Vec<Decoration>,
    /// The lines.
    pub lines: Vec<Line>,
    /// Overall width, ems.
    pub width: f64,
    /// Extent above the first baseline, ems.
    pub height: f64,
    /// Extent below the first baseline, ems (positive).
    pub depth: f64,
}

impl TextLayout {
    /// Number of submobjects (the `len(Text(...))` surface).
    #[must_use]
    pub fn submobject_count(&self) -> usize {
        self.glyphs.len()
    }

    /// The glyphs of a `Text[a:b]` submobject slice.
    #[must_use]
    pub fn submobject_slice(&self, start: usize, end: usize) -> &[PlacedTextGlyph] {
        let end = end.min(self.glyphs.len());
        let start = start.min(end);
        &self.glyphs[start..end]
    }

    /// The glyphs whose source spans are contained in a byte range — the
    /// `isolate=` surface, same containment semantics as the math span
    /// map.
    #[must_use]
    pub fn select(&self, range: (usize, usize)) -> Vec<usize> {
        self.glyphs
            .iter()
            .enumerate()
            .filter(|(_, g)| g.span.0 >= range.0 && g.span.1 <= range.1)
            .map(|(i, _)| i)
            .collect()
    }
}

/// Lay text out.
///
/// # Errors
///
/// Markup diagnostics, font-policy errors, and unmapped characters — all
/// named ([`TextError`]).
pub fn layout_text(book: &FontBook, req: &TextRequest<'_>) -> Result<TextLayout, TextError> {
    layout_text_with_style(book, req, &crate::markup::CharStyle::base())
}

/// Lay out text with a base style inherited by markup and overridden by maps.
/// Source bytes, glyph ordinals and the existing shaping/layout kernel are unchanged.
///
/// # Errors
/// Propagates the same font, markup and shaping errors as [`layout_text`].
pub fn layout_text_with_style(
    book: &FontBook,
    req: &TextRequest<'_>,
    base: &crate::markup::CharStyle,
) -> Result<TextLayout, TextError> {
    layout_text_with_break_spacing(book, req, base, &[])
}

/// Lay out a paragraph with additional vertical space (in ems) at its
/// explicit newlines. Soft wrapping keeps the request's usual line spacing.
///
/// # Errors
/// A nonempty spacing list must contain one finite distance per hard break.
/// The accumulated baselines must remain finite.
/// Shaping and font errors propagate as in [`layout_text_with_style`].
pub fn layout_text_with_break_spacing(
    book: &FontBook,
    req: &TextRequest<'_>,
    base: &crate::markup::CharStyle,
    break_spacing: &[f64],
) -> Result<TextLayout, TextError> {
    let mut chars = if req.markup {
        crate::markup::parse_markup_with_scoped_styles(req.text, base, req.maps.scoped_styles)?
    } else {
        crate::markup::plain_chars_with_scoped_styles(req.text, base, req.maps.scoped_styles)?
    };
    crate::maps::apply_maps(&mut chars, req.text, &req.maps);
    crate::maps::apply_overrides(&mut chars, req.overrides);
    let mut text = ParagraphItems {
        shaped: crate::shape::shape_for_layout(book, &chars, req.ligatures, req.width.is_some())?,
        // Use the decoded character with its original byte span. An escaped
        // markup space must behave the same as the literal Unicode scalar.
        fixed_spaces: if req.width.is_some() {
            chars
                .iter()
                .filter(|sc| crate::shape::is_nonbreaking_space(sc.ch))
                .map(|sc| sc.span.0)
                .collect()
        } else {
            Default::default()
        },
    };
    let mut lines = break_lines(&text, req);
    if req.ligatures
        && text
            .shaped
            .iter()
            .any(|item| matches!(item, ShapedItem::Opportunity { .. }))
    {
        // Line breaking looks at both sides of each possible split. Shape
        // the chosen lines as continuous runs so unused controls do not
        // disconnect an ffi ligature or split its original source range.
        let clean = ParagraphItems {
            shaped: crate::shape::shape(book, &chars, true)?,
            fixed_spaces: text.fixed_spaces.clone(),
        };
        let unwrapped = break_lines(
            &clean,
            &TextRequest {
                width: None,
                ..req.clone()
            },
        );
        if unwrapped
            .iter()
            .all(|line| line.natural_width <= req.width.unwrap_or(f64::INFINITY))
        {
            text = clean;
            lines = break_lines(&text, req);
        } else {
            let original = std::mem::take(&mut text.shaped);
            for line in &mut lines {
                let end = line.items.1 + usize::from(line.hyphen.is_some());
                let slice = &original[line.items.0..end];
                let start = text.shaped.len();
                if let (Some(first), Some(last)) = (slice.first(), slice.last()) {
                    let (lo, hi) = (item_span(first).0, item_span(last).1);
                    let from = chars.partition_point(|c| c.span.0 < lo);
                    let to = chars.partition_point(|c| c.span.1 <= hi);
                    let saved = line
                        .hyphen
                        .map(|_| std::mem::replace(&mut chars[to - 1].ch, '-'));
                    let shaped = crate::shape::shape(book, &chars[from..to], true)?;
                    if let Some(ch) = saved {
                        chars[to - 1].ch = ch;
                    }
                    text.shaped.extend(shaped);
                }
                *line = line_spec(
                    &text,
                    start,
                    text.shaped.len(),
                    line.hard_break,
                    line.indent,
                );
            }
        }
    }
    if !break_spacing.is_empty()
        && (lines.iter().filter(|line| line.hard_break).count() != break_spacing.len() + 1
            || !break_spacing.iter().all(|space| space.is_finite()))
    {
        return Err(TextError::Style {
            what: "expected one finite spacing adjustment per hard line break".into(),
        });
    }
    place(book, &text, &lines, req, break_spacing)
}

fn item_span(item: &ShapedItem) -> (usize, usize) {
    match item {
        ShapedItem::Glyph(g) => g.span,
        ShapedItem::Newline { span }
        | ShapedItem::Space { span, .. }
        | ShapedItem::Tab { span, .. }
        | ShapedItem::Opportunity { span, .. } => *span,
    }
}

struct ParagraphItems {
    shaped: Vec<ShapedItem>,
    fixed_spaces: Vec<usize>,
}

impl ParagraphItems {
    fn breakable(&self, item: &ShapedItem) -> bool {
        matches!(
            item,
            ShapedItem::Tab { .. } | ShapedItem::Opportunity { .. }
        ) || matches!(item, ShapedItem::Space { span, .. } if self.fixed_spaces.binary_search(&span.0).is_err())
    }
}

/// A line as item-index ranges plus which break ended it.
struct LineSpec {
    items: (usize, usize),
    /// Shaped discretionary hyphen appended when the selected break uses it.
    hyphen: Option<usize>,
    natural_width: f64,
    indent: f64,
    space_count: usize,
    /// Stretch spaces only after the last anchored tab column.
    stretch_from: usize,
    /// Justification never stretches a line ended by `\n` or end of text.
    hard_break: bool,
}

fn advance(x: f64, item: &ShapedItem) -> f64 {
    match item {
        ShapedItem::Glyph(g) => x + (g.kern + g.advance),
        ShapedItem::Space { width, .. } => x + width,
        ShapedItem::Tab { interval, .. } if *interval > 0.0 => {
            ((x / interval).floor() + 1.0) * interval
        }
        ShapedItem::Opportunity { join_kern, .. } => x + join_kern,
        ShapedItem::Tab { .. } | ShapedItem::Newline { .. } => x,
    }
}

/// Break into lines: paragraphs split at `\n` (always hard); within a
/// paragraph, break at spaces per the requested breaker when a measure is
/// set.
fn break_lines(text: &ParagraphItems, req: &TextRequest<'_>) -> Vec<LineSpec> {
    let items = &text.shaped;
    let mut out = Vec::new();
    let mut para_start = 0;
    for (ix, item) in items.iter().enumerate() {
        if matches!(item, ShapedItem::Newline { .. }) {
            break_paragraph(text, para_start, ix, req, &mut out);
            para_start = ix + 1;
        }
    }
    break_paragraph(text, para_start, items.len(), req, &mut out);
    out
}

fn break_paragraph(
    text: &ParagraphItems,
    start: usize,
    end: usize,
    req: &TextRequest<'_>,
    out: &mut Vec<LineSpec>,
) {
    let items = &text.shaped;
    let indent = if out.is_empty() { req.indent } else { 0.0 };
    let measure = req.width;
    let Some(measure) = measure else {
        out.push(line_spec(text, start, end, true, indent));
        return;
    };
    // Word extents: (first item, one-past-last item, width).
    let words = split_words(text, start, end);
    if words.is_empty() {
        out.push(line_spec(text, start, end, true, indent));
        return;
    }
    // Only the whitespace consumed at a soft line break disappears. The
    // first word retains its author's spaces and tabs, including in Code.
    let first_x = items[start..words[0].0].iter().fold(indent, advance);
    let breaks = match req.breaker {
        LineBreaker::Greedy => greedy_breaks(items, &words, measure, first_x),
        LineBreaker::LeastBadness => {
            let has_tabs = items[start..end]
                .iter()
                .any(|item| matches!(item, ShapedItem::Tab { .. }));
            least_badness_breaks(items, &words, measure, first_x, has_tabs)
        }
    };
    let mut word_ix = 0;
    for (bi, &break_after) in breaks.iter().enumerate() {
        let first_word = words[word_ix];
        let last_word = words[break_after];
        let is_last = bi == breaks.len() - 1;
        out.push(line_spec(
            text,
            if bi == 0 { start } else { first_word.0 },
            last_word.1,
            is_last,
            if bi == 0 { indent } else { 0.0 },
        ));
        word_ix = break_after + 1;
    }
}

fn line_spec(
    text: &ParagraphItems,
    start: usize,
    end: usize,
    hard_break: bool,
    indent: f64,
) -> LineSpec {
    let items = &text.shaped;
    let mut width = indent;
    let mut space_count = 0;
    let mut stretch_from = start;
    let mut has_word = false;
    for (offset, item) in items[start..end].iter().enumerate() {
        width = advance(width, item);
        if matches!(item, ShapedItem::Tab { .. }) {
            space_count = 0;
            has_word = false;
            stretch_from = start + offset + 1;
        } else if matches!(item, ShapedItem::Opportunity { .. }) {
            continue;
        } else if !text.breakable(item) {
            has_word = true;
        } else if has_word {
            space_count += 1;
        } else {
            stretch_from = start + offset + 1;
        }
    }
    let hyphen = (!hard_break && break_hyphen(items, end).is_some()).then_some(end);
    if hyphen.is_some() {
        width += hyphen_width(items, end);
    }
    LineSpec {
        items: (start, end),
        hyphen,
        natural_width: width,
        indent,
        space_count,
        stretch_from,
        hard_break,
    }
}

/// Words within a paragraph: `(first item, one-past-last, width)`,
/// excluding surrounding spaces.
fn split_words(text: &ParagraphItems, start: usize, end: usize) -> Vec<(usize, usize, f64)> {
    let items = &text.shaped;
    let mut words = Vec::new();
    let mut ix = start;
    while ix < end {
        if text.breakable(&items[ix]) {
            ix += 1;
            continue;
        }
        let word_start = ix;
        let mut width = 0.0;
        while ix < end && !text.breakable(&items[ix]) {
            width = advance(width, &items[ix]);
            ix += 1;
        }
        words.push((word_start, ix, width));
    }
    words
}

/// Advance through interword space, anchoring tabs to the current line.
/// Accumulate consecutive spaces before adding them to the pen position,
/// preserving the established reduction order of ordinary paragraphs.
fn advance_gap(items: &[ShapedItem], mut x: f64) -> f64 {
    let mut spaces = 0.0;
    for item in items {
        if let ShapedItem::Space { width, .. } = item {
            spaces += width;
        } else {
            x = advance(x + spaces, item);
            spaces = 0.0;
        }
    }
    x + spaces
}

fn append_word(items: &[ShapedItem], words: &[(usize, usize, f64)], w: usize, x: f64) -> f64 {
    advance_gap(&items[words[w - 1].1..words[w].0], x) + words[w].2
}

/// A hyphen immediately between parts of a word is conditional. A mark next
/// to whitespace, a second control, or the end of a paragraph has no ink.
fn break_hyphen(items: &[ShapedItem], end: usize) -> Option<&crate::shape::ShapedGlyph> {
    match items.get(end..)?.get(..2)? {
        [ShapedItem::Opportunity { hyphen, .. }, ShapedItem::Glyph(_)] => hyphen.as_ref(),
        _ => None,
    }
}

fn hyphen_width(items: &[ShapedItem], end: usize) -> f64 {
    break_hyphen(items, end).map_or(0.0, |g| g.kern + g.advance)
}

/// Greedy: last word index of each line.
fn greedy_breaks(
    items: &[ShapedItem],
    words: &[(usize, usize, f64)],
    measure: f64,
    indent: f64,
) -> Vec<usize> {
    let mut breaks = Vec::new();
    let mut first = 0;
    while first < words.len() {
        let mut best = first;
        let mut width = words[first].2 + if first == 0 { indent } else { 0.0 };
        for last in first..words.len() {
            if last != first {
                width = append_word(items, words, last, width);
                if width > measure {
                    break;
                }
            }
            // An unbreakable overwide first segment still makes progress.
            // Check the displayed hyphen only for this candidate endpoint:
            // moving on to another segment removes it again.
            if last + 1 == words.len() || width + hyphen_width(items, words[last].1) <= measure {
                best = last;
            }
        }
        breaks.push(best);
        first = best + 1;
    }
    breaks
}

fn line_cost(measure: f64, width: f64, last: bool) -> f64 {
    let slack = (measure - width).max(0.0);
    let badness = if last { 0.0 } else { slack * slack };
    let over_penalty = (width - measure).max(0.0) * 1e6;
    badness + over_penalty
}

/// Least-badness over the same break points: minimize Σ slack² for every
/// line but the last (the Knuth–Plass criterion restricted to word
/// boundaries, computed by DP).
fn least_badness_breaks(
    items: &[ShapedItem],
    words: &[(usize, usize, f64)],
    measure: f64,
    indent: f64,
    has_tabs: bool,
) -> Vec<usize> {
    let n = words.len();
    let mut best = vec![(f64::INFINITY, 0); n + 1];
    best[0] = (0.0, 0);
    if has_tabs {
        // Extend each candidate line left-to-right. Tabs depend on the
        // distance already laid out on that line, so widths cannot be added
        // in reverse. A single overwide word remains a legal line.
        for first in 0..n {
            let mut width = if first == 0 { indent } else { 0.0 } + words[first].2;
            for last in first..n {
                if last != first {
                    width = append_word(items, words, last, width);
                    if width > measure {
                        break;
                    }
                }
                let endpoint = if last + 1 == n {
                    width
                } else {
                    width + hyphen_width(items, words[last].1)
                };
                if last > first && endpoint > measure {
                    continue;
                }
                let cost = best[first].0 + line_cost(measure, endpoint, last + 1 == n);
                // Preserve the latest predecessor on a tie.
                if cost <= best[last + 1].0 {
                    best[last + 1] = (cost, first);
                }
            }
        }
    } else {
        // Ordinary paragraphs retain the original right-to-left summation and
        // tie order, even for non-binary font sizes very close to a break.
        for j in 1..=n {
            // Try a line of words i..j (1-based end).
            let mut width = 0.0;
            for i in (1..=j).rev() {
                width += words[i - 1].2;
                if i < j {
                    let gap = &items[words[i - 1].1..words[i].0];
                    width += advance_gap(gap, 0.0);
                }
                let mut line_width = if i == 1 { width + indent } else { width };
                if j < n {
                    line_width += hyphen_width(items, words[j - 1].1);
                }
                if line_width > measure && i < j {
                    break;
                }
                let total = best[i - 1].0 + line_cost(measure, line_width, j == n);
                if total < best[j].0 {
                    best[j] = (total, i - 1);
                }
            }
        }
    }
    // Recover break positions (last word of each line, 0-based).
    let mut breaks = Vec::new();
    let mut j = n;
    while j > 0 {
        breaks.push(j - 1);
        j = best[j].1;
    }
    breaks.reverse();
    breaks
}

/// One pending decoration run with its resolved paint and font metrics.
struct DecoRun {
    x: f64,
    baseline: f64,
    size: f64,
    span: (usize, usize),
    fill: Option<Srgb>,
}

/// Decoration metrics, ems.
const UNDERLINE_Y: f64 = -0.12;
const STRIKE_Y: f64 = 0.16;
const DECO_THICKNESS: f64 = 0.045;

#[allow(clippy::too_many_lines)]
fn place(
    book: &FontBook,
    text: &ParagraphItems,
    lines: &[LineSpec],
    req: &TextRequest<'_>,
    break_spacing: &[f64],
) -> Result<TextLayout, TextError> {
    let items = &text.shaped;
    let measure = req.width;
    let max_natural = lines
        .iter()
        .map(|l| l.natural_width)
        .fold(0.0_f64, f64::max);
    let frame = measure.unwrap_or(max_natural);
    let mut layout = TextLayout::default();
    let mut baseline = 0.0_f64;
    let skip = BASELINE_SKIP * req.line_spacing;
    let mut adjustments = break_spacing.iter();
    for (line_ix, spec) in lines.iter().enumerate() {
        if line_ix > 0 {
            baseline -= skip;
            if lines[line_ix - 1].hard_break
                && let Some(extra) = adjustments.next()
            {
                baseline -= extra;
            }
            if !baseline.is_finite() {
                return Err(TextError::Style {
                    what: "hard line break spacing exceeds the layout range".into(),
                });
            }
        }
        let extra = (frame - spec.natural_width).max(0.0);
        let (origin, space_stretch) = if req.justify && !spec.hard_break && spec.space_count > 0 {
            (0.0, extra / spec.space_count as f64)
        } else {
            let x0 = match req.align {
                Align::Left => 0.0,
                Align::Center => extra / 2.0,
                Align::Right => extra,
            };
            (x0, 0.0)
        };
        let mut x = origin + spec.indent;
        let glyph_start = layout.glyphs.len();
        let mut underline: Option<DecoRun> = None;
        let mut strike: Option<DecoRun> = None;
        let end = spec.items.1 + usize::from(spec.hyphen.is_some());
        for (offset, item) in items[spec.items.0..end].iter().enumerate() {
            match item {
                ShapedItem::Newline { .. } => {}
                ShapedItem::Tab { .. } | ShapedItem::Space { .. } => {
                    flush_deco(&mut layout, &mut underline, x, false);
                    flush_deco(&mut layout, &mut strike, x, true);
                    if let ShapedItem::Space { width, .. } = item {
                        let stretch =
                            if spec.items.0 + offset >= spec.stretch_from && text.breakable(item) {
                                space_stretch
                            } else {
                                0.0
                            };
                        x += width + stretch;
                    } else {
                        x = origin + advance(x - origin, item);
                    }
                }
                ShapedItem::Opportunity { join_kern, .. }
                    if spec.hyphen != Some(spec.items.0 + offset) =>
                {
                    x += join_kern;
                }
                ShapedItem::Opportunity { hyphen: None, .. } => {}
                ShapedItem::Opportunity {
                    hyphen: Some(g), ..
                }
                | ShapedItem::Glyph(g) => {
                    x += g.kern;
                    let y = baseline + g.baseline_shift;
                    layout.glyphs.push(PlacedTextGlyph {
                        face: g.face.clone(),
                        gid: g.gid,
                        ch: g.ch,
                        x,
                        y,
                        size: g.size,
                        span: g.span,
                        char_index: g.char_index,
                        cluster_len: g.cluster_len,
                        submobject_index: layout.glyphs.len(),
                        line: line_ix,
                        fill: g.fill,
                    });
                    let face = book.resolve_face(&g.face.family, g.face.key)?;
                    let m = glyph_metrics(face, g.gid);
                    layout.height = layout.height.max(y + m.height * g.size);
                    layout.depth = layout.depth.max(-(y - m.depth * g.size));
                    append_deco(&mut layout, &mut underline, g, x, y, false);
                    append_deco(&mut layout, &mut strike, g, x, y, true);
                    x += g.advance;
                    layout.width = layout.width.max(x);
                }
            }
        }
        flush_deco(&mut layout, &mut underline, x, false);
        flush_deco(&mut layout, &mut strike, x, true);
        layout.lines.push(Line {
            baseline,
            width: x,
            glyphs: (glyph_start, layout.glyphs.len()),
        });
        layout.depth = layout.depth.max(-baseline);
    }
    Ok(layout)
}

fn append_deco(
    layout: &mut TextLayout,
    run: &mut Option<DecoRun>,
    glyph: &crate::shape::ShapedGlyph,
    x: f64,
    baseline: f64,
    strike: bool,
) {
    if !(if strike {
        glyph.strike
    } else {
        glyph.underline
    }) {
        flush_deco(layout, run, x, strike);
        return;
    }
    if let Some(active) = run
        && active.fill == glyph.fill
        && active.size.to_bits() == glyph.size.to_bits()
        && active.baseline.to_bits() == baseline.to_bits()
    {
        active.span.1 = glyph.span.1;
        return;
    }
    flush_deco(layout, run, x, strike);
    *run = Some(DecoRun {
        x,
        baseline,
        size: glyph.size,
        span: glyph.span,
        fill: glyph.fill,
    });
}

fn flush_deco(layout: &mut TextLayout, run: &mut Option<DecoRun>, x_end: f64, strike: bool) {
    if let Some(run) = run.take() {
        let offset = if strike { STRIKE_Y } else { UNDERLINE_Y };
        layout.decorations.push(Decoration {
            x: run.x,
            y: run.baseline + offset * run.size,
            width: (x_end - run.x).max(0.0),
            height: DECO_THICKNESS * run.size,
            span: run.span,
            fill: run.fill,
        });
    }
}
