//! Rich text authoring over Scribe's existing font, span and layout authorities.
//! No font discovery, markup rewriting, second shaper or external process.
#[path = "portal_markdown.rs"]
mod markdown;
#[path = "portal_svg_ingress.rs"]
mod svg_ingress;
#[path = "portal_table.rs"]
mod table;
#[path = "portal_typesetting.rs"]
mod typesetting;

use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyModule};

use super::{
    BridgeMobject, hoist_descendant_records, install_native_tree, native_error, srgb_from_py,
    with_font_book,
};
use fmn_core::color::Srgb;

const MAX_BYTES: usize = 262_144;
const MAX_ITEMS: usize = 4096;
const MAX_STYLE_WORK: usize = 16_777_216;

/// Reuse the library's compact span map over the current live metadata.
///
/// Python's ordinary copy/become and numeric-part replacement already own
/// these fields. Reading them at the boundary avoids a second cached index.
fn string_span_map(source: &str, spans: Vec<(usize, usize)>) -> PyResult<fmn_library::SpanMapData> {
    if spans
        .iter()
        .any(|&(start, end)| start > end || source.get(start..end).is_none())
    {
        return Err(super::tex_error(
            "native string spans must be valid UTF-8 byte intervals",
        ));
    }
    Ok(fmn_library::SpanMapData {
        source: std::sync::Arc::from(source),
        entries: spans
            .into_iter()
            .map(|(start, end)| fmn_library::SpanMapEntry {
                start,
                end,
                // Kind does not participate in selection; live objects
                // retain their original native glyph/rule/path classes.
                kind: fmn_library::SpanKindU8::TextGlyph,
            })
            .collect(),
    })
}

/// Literal matching uses Scribe, while Python callers see character offsets.
#[pyfunction]
fn _string_find_spans(source: &str, needle: &str) -> Vec<(usize, usize)> {
    if needle.is_empty() {
        // Preserve the Reference's re.finditer("", source) boundary matches.
        return (0..=source.chars().count())
            .map(|index| (index, index))
            .collect();
    }
    let mut byte_offset = 0;
    let mut char_offset = 0;
    fmn_library::SpanMapData::find_occurrences(source, needle)
        .into_iter()
        .map(|(start, end)| {
            char_offset += source[byte_offset..start].chars().count();
            let first = char_offset;
            char_offset += source[start..end].chars().count();
            byte_offset = end;
            (first, char_offset)
        })
        .collect()
}

/// Literal, regex and explicit-range selectors share whole-primitive selection.
#[pyfunction]
fn _string_span_selections(
    source: &str,
    spans: Vec<(usize, usize)>,
    selections: Vec<(usize, usize)>,
) -> PyResult<Vec<Vec<usize>>> {
    let data = string_span_map(source, spans)?;
    if selections
        .iter()
        .any(|&(start, end)| source.get(start..end).is_none())
    {
        return Err(super::tex_error(
            "string selections must be valid UTF-8 byte intervals",
        ));
    }
    Ok(data.select_ranges(&selections))
}

/// Search one round on native source keys. Python owns the next round's mask:
/// a grouped glyph can claim other slots in its live mobject family.
#[pyfunction]
fn _string_longest_block(
    py: Python<'_>,
    source: Vec<Option<pyo3::pybacked::PyBackedStr>>,
    target: Vec<Option<pyo3::pybacked::PyBackedStr>>,
) -> PyResult<(usize, usize, usize)> {
    use fmn_library::text_matching::{MAX_MATCHING_PARTS, longest_common_string_block};

    if source.len().max(target.len()) > MAX_MATCHING_PARTS {
        return Err(PyValueError::new_err(
            "string matching exceeds the 65536-part budget",
        ));
    }
    Ok(py.detach(|| {
        longest_common_string_block(
            source.iter().map(Option::as_deref),
            target.iter().map(Option::as_deref),
        )
    }))
}

/// Match complete source occurrences without reclaiming already-owned parts.
#[pyfunction]
fn _string_matching_occurrences(
    source: &str,
    spans: Vec<(usize, usize)>,
    needle: &str,
    unavailable: Vec<bool>,
) -> PyResult<Vec<Vec<usize>>> {
    let data = string_span_map(source, spans)?;
    if unavailable.len() != data.entries.len() {
        return Err(super::tex_error(
            "matching availability must have one entry per native source-span part",
        ));
    }
    let ranges = fmn_library::SpanMapData::find_occurrences(source, needle);
    if ranges.is_empty() {
        return Ok(Vec::new());
    }
    // Literal occurrences are disjoint and sorted. Each glyph overlaps one
    // interval of occurrence indices, even if a macro spans the entire text.
    let mut exclusions = vec![(0, 0); ranges.len()];
    for (entry, taken) in data.entries.iter().zip(unavailable) {
        let first = ranges.partition_point(|&(_, end)| end <= entry.start);
        let past = ranges.partition_point(|&(start, _)| start < entry.end);
        if first >= past {
            continue;
        }
        let (start, end) = ranges[first];
        let (blocked, split) = &mut exclusions[first];
        if taken {
            *blocked = (*blocked).max(past);
        } else if past > first + 1 || start > entry.start || end < entry.end {
            *split = (*split).max(past);
        }
    }
    let (mut blocked_until, mut split_until) = (0, 0);
    let mut available = Vec::new();
    for (i, (range, (blocked, split))) in ranges.into_iter().zip(exclusions).enumerate() {
        blocked_until = blocked_until.max(blocked);
        split_until = split_until.max(split);
        // Previously claimed ink vetoes the entire occurrence, including a
        // split that would otherwise be an authoring error.
        if i >= blocked_until {
            if i < split_until {
                return Err(super::tex_error(format!(
                    "Matching key {needle:?} splits a native source-span part"
                )));
            }
            available.push(range);
        }
    }
    Ok(data
        .select_ranges(&available)
        .into_iter()
        .filter(|group| !group.is_empty())
        .collect())
}

/// Count native primitives for a snippet absent from the live formula.
#[pyfunction]
fn _tex_substring_path_count(
    source: &str,
    text_mode: bool,
    template: &str,
    preamble: &str,
) -> PyResult<usize> {
    if source.len() > MAX_BYTES {
        return Err(super::tex_error(format!(
            "TeX substring exceeds the {MAX_BYTES}-byte source limit"
        )));
    }
    with_tex_template(template, |engine| {
        if text_mode {
            fmn_library::TexText::new(source)
                .preamble(preamble)
                .build(engine)
        } else {
            fmn_library::Tex::new(source)
                .preamble(preamble)
                .build(engine)
        }
        .map(|tex| tex.len())
        .map_err(super::tex_error)
    })
}

thread_local! {
    static BASIC_TEX_ENGINE: std::cell::OnceCell<fmn_library::TexEngine> =
        const { std::cell::OnceCell::new() };
    static EMPTY_TEX_ENGINE: std::cell::OnceCell<fmn_library::TexEngine> =
        const { std::cell::OnceCell::new() };
}

/// Reuse a bounded set of native engines; never share mutable macro state.
pub(crate) fn with_tex_template<T>(
    template: &str,
    operation: impl FnOnce(&fmn_library::TexEngine) -> PyResult<T>,
) -> PyResult<T> {
    if template.len() > 1024 {
        return Err(PyValueError::new_err(
            "Tex template exceeds 1024 UTF-8 bytes",
        ));
    }
    let registry = fmn_config::PackRegistry::builtin();
    let pack = registry
        .resolve_template(if template.is_empty() {
            "default"
        } else {
            template
        })
        .map_err(super::tex_error)?;
    let cell = match pack.name {
        "default" => return super::with_tex_engine(operation),
        "basic" => &BASIC_TEX_ENGINE,
        "empty" => &EMPTY_TEX_ENGINE,
        _ => return Err(super::tex_error("native Tex pack has no engine slot")),
    };
    cell.with(|cell| {
        if cell.get().is_none() {
            let engine =
                fmn_library::TexEngine::new(pack.content_id, None).map_err(super::tex_error)?;
            let _ = cell.set(engine);
        }
        operation(cell.get().expect("initialized above"))
    })
}

/// Admission happens before a Python constructor installs its live state.
#[pyfunction]
fn _validate_tex_options(template: &str, preamble: &str, text_mode: bool) -> PyResult<()> {
    with_tex_template(template, |engine| {
        if preamble.is_empty() {
            return Ok(());
        }
        if text_mode {
            fmn_library::TexText::new("")
                .preamble(preamble)
                .build(engine)
        } else {
            fmn_library::Tex::new("").preamble(preamble).build(engine)
        }
        .map(|_| ())
        .map_err(super::tex_error)
    })
}

fn number(options: &Bound<'_, PyDict>, name: &str, default: f64, positive: bool) -> PyResult<f64> {
    let value = match options.get_item(name)? {
        Some(v) => v.extract::<f64>()?,
        None => default,
    };
    if !value.is_finite() || (positive && value <= 0.0) || value.abs() > f64::from(f32::MAX) {
        return Err(PyValueError::new_err(format!(
            "Text {name} must be finite, f32-representable{}",
            if positive { " and positive" } else { "" }
        )));
    }
    Ok(value)
}

fn string(options: &Bound<'_, PyDict>, name: &str, default: &str) -> PyResult<String> {
    match options.get_item(name)? {
        Some(v) => v.extract(),
        None => Ok(default.to_owned()),
    }
}

fn flag(options: &Bound<'_, PyDict>, name: &str, default: bool) -> PyResult<bool> {
    match options.get_item(name)? {
        Some(v) => v.extract(),
        None => Ok(default),
    }
}

#[derive(Default)]
struct TextStyleBudget {
    ranges: usize,
    work: usize,
}

impl TextStyleBudget {
    fn charge(&mut self, work: usize) -> PyResult<()> {
        self.work = self.work.saturating_add(work);
        if self.work > MAX_STYLE_WORK {
            return Err(PyValueError::new_err(
                "Text style matching exceeds the 16777216-byte-work budget",
            ));
        }
        Ok(())
    }
}

enum TextSelector {
    Literal(String),
    Ranges(Vec<(usize, usize)>),
}

impl TextSelector {
    fn from_py(
        value: &Bound<'_, PyAny>,
        source: &str,
        budget: &mut TextStyleBudget,
    ) -> PyResult<Self> {
        if let Ok(literal) = value.extract::<String>() {
            budget.charge(source.len().max(1))?;
            return Ok(Self::Literal(literal));
        }
        if value.len()? > (MAX_BYTES + 1).saturating_sub(budget.ranges) {
            return Err(PyValueError::new_err(
                "Text selectors exceed the 262145-range budget",
            ));
        }
        let mut ranges = Vec::new();
        for range in value.try_iter()? {
            if budget.ranges == MAX_BYTES + 1 {
                return Err(PyValueError::new_err(
                    "Text selectors exceed the 262145-range budget",
                ));
            }
            let (start, end): (usize, usize) = range?.extract().map_err(|_| {
                PyTypeError::new_err(
                    "Text selectors must be literal strings or resolved UTF-8 byte ranges",
                )
            })?;
            if start > end || source.get(start..end).is_none() {
                return Err(PyValueError::new_err(
                    "Text style selectors must be valid UTF-8 source byte ranges",
                ));
            }
            budget.ranges += 1;
            budget.charge((end - start).max(1))?;
            ranges.push((start, end));
        }
        Ok(Self::Ranges(ranges))
    }

    fn work(&self, source: &str) -> usize {
        match self {
            Self::Literal(_) => source.len().max(1),
            Self::Ranges(ranges) => ranges.iter().fold(0usize, |total, &(start, end)| {
                total.saturating_add((end - start).max(1))
            }),
        }
    }

    fn native(&self) -> fmn_library::text::SourceSelector<'_> {
        match self {
            Self::Literal(key) => fmn_library::text::SourceSelector::Literal(key),
            Self::Ranges(ranges) => fmn_library::text::SourceSelector::Ranges(ranges),
        }
    }
}

fn pairs<T>(
    options: &Bound<'_, PyDict>,
    name: &str,
    source: &str,
    budget: &mut TextStyleBudget,
) -> PyResult<Vec<(TextSelector, T)>>
where
    for<'a, 'py> T: FromPyObject<'a, 'py>,
{
    let Some(value) = options.get_item(name)? else {
        return Ok(Vec::new());
    };
    if value.len()? > MAX_ITEMS {
        return Err(PyValueError::new_err("Text style map exceeds 4096 entries"));
    }
    let mut result = Vec::new();
    for pair in value.try_iter()? {
        if result.len() == MAX_ITEMS {
            return Err(PyValueError::new_err("Text style map exceeds 4096 entries"));
        }
        let pair = pair?;
        if pair.len()? != 2 {
            return Err(PyTypeError::new_err(format!(
                "Text {name} must be ordered selector/value pairs"
            )));
        }
        let selector = TextSelector::from_py(&pair.get_item(0)?, source, budget)?;
        result.push((
            selector,
            pair.get_item(1)?
                .extract::<T>()
                .map_err(|error| -> PyErr { error.into() })?,
        ));
    }
    Ok(result)
}

fn colors(
    options: &Bound<'_, PyDict>,
    source: &str,
    budget: &mut TextStyleBudget,
) -> PyResult<Vec<(TextSelector, Vec<Srgb>)>> {
    let Some(value) = options.get_item("t2g")? else {
        return Ok(Vec::new());
    };
    if value.len()? > MAX_ITEMS {
        return Err(PyValueError::new_err(
            "Text gradient map exceeds 4096 entries",
        ));
    }
    let mut result = Vec::new();
    let mut total = 0usize;
    for pair in value.try_iter()? {
        if result.len() == MAX_ITEMS {
            return Err(PyValueError::new_err(
                "Text gradient map exceeds 4096 entries",
            ));
        }
        let pair = pair?;
        if pair.len()? != 2 {
            return Err(PyTypeError::new_err("Text gradient entries must be pairs"));
        }
        let key = TextSelector::from_py(&pair.get_item(0)?, source, budget)?;
        let stops = pair.get_item(1)?;
        if stops.len()? > MAX_ITEMS - total {
            return Err(PyValueError::new_err(
                "Text gradients exceed 4096 total stops",
            ));
        }
        let mut converted = Vec::new();
        for stop in stops.try_iter()? {
            if total == MAX_ITEMS {
                return Err(PyValueError::new_err(
                    "Text gradients exceed 4096 total stops",
                ));
            }
            total += 1;
            let color = srgb_from_py(&stop?)?;
            if [color.r, color.g, color.b]
                .iter()
                .any(|v| !v.is_finite() || !(0.0..=1.0).contains(v))
            {
                return Err(PyValueError::new_err(
                    "Text colors must be finite RGB values in [0, 1]",
                ));
            }
            converted.push(color);
        }
        budget.charge(key.work(source).saturating_mul(converted.len()))?;
        result.push((key, converted));
    }
    Ok(result)
}

/// Own Python-provided strings until every borrowed native scope has finished
/// shaping. The field set is deliberately smaller than arbitrary Pango markup.
#[derive(Default)]
struct ConfiguredTextFields {
    color: Option<Srgb>,
    family: Option<String>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strike: Option<bool>,
    size: Option<fmn_library::text::SizeChange>,
}

impl ConfiguredTextFields {
    fn native(&self) -> fmn_library::text::StyleFields<'_> {
        fmn_library::text::StyleFields {
            color: self.color,
            family: self.family.as_deref(),
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            strike: self.strike,
            size: self.size,
        }
    }

    fn from_py(value: &Bound<'_, PyAny>) -> PyResult<Self> {
        let values = value
            .cast::<PyDict>()
            .map_err(|_| PyTypeError::new_err("native text style fields must be a dictionary"))?;
        let mut fields = Self::default();
        for (key, value) in values.iter() {
            let key = key.extract::<String>()?;
            match key.as_str() {
                "color" => {
                    let (r, g, b): (f64, f64, f64) = value.extract()?;
                    if [r, g, b]
                        .iter()
                        .any(|v| !v.is_finite() || !(0.0..=1.0).contains(v))
                    {
                        return Err(PyValueError::new_err(
                            "native text foreground must contain finite RGB channels in [0, 1]",
                        ));
                    }
                    fields.color = Some(Srgb { r, g, b });
                }
                "family" => {
                    let family: String = value.extract()?;
                    if family.len() > 1024 {
                        return Err(PyValueError::new_err(
                            "native text font family exceeds 1024 UTF-8 bytes",
                        ));
                    }
                    fields.family = Some(family);
                }
                "bold" => fields.bold = Some(value.extract()?),
                "italic" => fields.italic = Some(value.extract()?),
                "underline" => fields.underline = Some(value.extract()?),
                "strike" => fields.strike = Some(value.extract()?),
                "size" => fields.size = Some(configured_size(&value, "native text size")?),
                _ => {
                    return Err(PyTypeError::new_err(format!(
                        "unknown native text style field: {key}"
                    )));
                }
            }
        }
        Ok(fields)
    }
}

fn configured_size(
    value: &Bound<'_, PyAny>,
    name: &str,
) -> PyResult<fmn_library::text::SizeChange> {
    let (kind, amount): (String, f64) = value.extract()?;
    if !amount.is_finite() || amount <= 0.0 || amount > f64::from(f32::MAX) {
        return Err(PyValueError::new_err(format!(
            "{name} must be finite, positive and f32-representable"
        )));
    }
    match kind.as_str() {
        "absolute" => Ok(fmn_library::text::SizeChange::Absolute(amount)),
        "relative" => Ok(fmn_library::text::SizeChange::Relative(amount)),
        _ => Err(PyValueError::new_err(format!(
            "{name} must be absolute or relative"
        ))),
    }
}

type ConfiguredTextScope = ((usize, usize), ConfiguredTextFields);

fn configured_scopes(
    options: &Bound<'_, PyDict>,
    source: &str,
    budget: &mut TextStyleBudget,
) -> PyResult<Vec<ConfiguredTextScope>> {
    let Some(value) = options.get_item("scoped_styles")? else {
        return Ok(Vec::new());
    };
    if value.len()? > MAX_ITEMS {
        return Err(PyValueError::new_err(
            "Text scoped styles exceed the 4096-entry budget",
        ));
    }
    if value.len()? > (MAX_BYTES + 1).saturating_sub(budget.ranges) {
        return Err(PyValueError::new_err(
            "Text selectors exceed the 262145-range budget",
        ));
    }
    let mut scopes = Vec::new();
    for item in value.try_iter()? {
        if scopes.len() == MAX_ITEMS {
            return Err(PyValueError::new_err(
                "Text scoped styles exceed the 4096-entry budget",
            ));
        }
        if budget.ranges == MAX_BYTES + 1 {
            return Err(PyValueError::new_err(
                "Text selectors exceed the 262145-range budget",
            ));
        }
        let item = item?;
        if item.len()? != 3 {
            return Err(PyTypeError::new_err(
                "native text scopes must be (start, end, fields) triples",
            ));
        }
        let start: usize = item.get_item(0)?.extract()?;
        let end: usize = item.get_item(1)?.extract()?;
        if start > end || source.get(start..end).is_none() {
            return Err(PyValueError::new_err(
                "Text style scopes must be valid UTF-8 source byte ranges",
            ));
        }
        let fields = item.get_item(2)?;
        let parsed = ConfiguredTextFields::from_py(&fields)?;
        budget.ranges += 1;
        budget.charge((end - start).max(1).saturating_mul(fields.len()?.max(1)))?;
        scopes.push(((start, end), parsed));
    }
    Ok(scopes)
}

/// Validate scene coordinates before the native family narrows its f64
/// geometry to f32 records. Scoped relative sizes may multiply beyond one
/// field's magnitude; the final scene scale decides whether they fit.
fn validate_text_geometry(root: &fmn_library::VMobject) -> PyResult<()> {
    let mut pending = vec![root];
    while let Some(member) = pending.pop() {
        if member
            .points()
            .iter()
            .flatten()
            .any(|coordinate| !coordinate.is_finite() || coordinate.abs() > f64::from(f32::MAX))
        {
            return Err(PyValueError::new_err(
                "native Text scene coordinates must be finite and f32-representable",
            ));
        }
        pending.extend(member.children());
    }
    Ok(())
}

#[pyfunction]
fn _build_styled_text<'py>(
    slf: &Bound<'py, BridgeMobject>,
    factory: &Bound<'py, PyAny>,
    text: &str,
    markup: bool,
    hoist_records: bool,
    options: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyList>> {
    if text.len() > MAX_BYTES {
        return Err(PyValueError::new_err("Text source exceeds 262144 bytes"));
    }
    for key in options.keys().iter() {
        let key = key.extract::<String>()?;
        if ![
            "font_size",
            "font",
            "bold",
            "italic",
            "alignment",
            "line_spacing",
            "line_width",
            "justify",
            "indent",
            "disable_ligatures",
            "t2f",
            "t2s",
            "t2w",
            "t2g",
            "code_language",
            "code_style",
            "global_style",
            "scoped_styles",
            "line_height",
        ]
        .contains(&key.as_str())
        {
            return Err(PyTypeError::new_err(format!(
                "unknown native Text option: {key}"
            )));
        }
    }
    let font = string(options, "font", "")?;
    let align = match string(options, "alignment", "LEFT")?.as_str() {
        "LEFT" => fmn_library::text::Align::Left,
        "CENTER" => fmn_library::text::Align::Center,
        "RIGHT" => fmn_library::text::Align::Right,
        _ => {
            return Err(PyValueError::new_err(
                "Text alignment must be LEFT, CENTER or RIGHT",
            ));
        }
    };
    let mut budget = TextStyleBudget::default();
    let families = pairs::<String>(options, "t2f", text, &mut budget)?;
    let slants = pairs::<bool>(options, "t2s", text, &mut budget)?;
    let weights = pairs::<bool>(options, "t2w", text, &mut budget)?;
    let gradients = colors(options, text, &mut budget)?;
    let global = options
        .get_item("global_style")?
        .map(|value| ConfiguredTextFields::from_py(&value))
        .transpose()?
        .unwrap_or_default();
    let scopes = configured_scopes(options, text, &mut budget)?;
    let scoped_styles: Vec<_> = scopes
        .iter()
        .map(|(range, fields)| fmn_library::text::ScopedStyle {
            range: *range,
            fields: fields.native(),
        })
        .collect();
    let count = families.len() + slants.len() + weights.len() + gradients.len();
    use fmn_library::text::SourceStyle;
    let mut source_styles = Vec::with_capacity(count);
    source_styles.extend(families.iter().map(|(selector, family)| SourceStyle {
        family: Some(family.as_str()),
        ..SourceStyle::new(selector.native())
    }));
    source_styles.extend(slants.iter().map(|(selector, italic)| SourceStyle {
        italic: Some(*italic),
        ..SourceStyle::new(selector.native())
    }));
    source_styles.extend(weights.iter().map(|(selector, bold)| SourceStyle {
        bold: Some(*bold),
        ..SourceStyle::new(selector.native())
    }));
    source_styles.extend(gradients.iter().map(|(selector, stops)| SourceStyle {
        gradient: stops,
        ..SourceStyle::new(selector.native())
    }));
    // Highlight by original byte position, never substring/color replacement.
    // The public Code class selects its default bundled family separately so
    // explicit fonts and local face maps retain the ordinary text semantics.
    let code_styles = if options.contains("code_language")? {
        if markup {
            return Err(PyValueError::new_err(
                "Code source must be literal, not markup",
            ));
        }
        let language = string(options, "code_language", "")?;
        let style = string(options, "code_style", "monokai")?;
        if language.len() > 1024 || style.len() > 1024 {
            return Err(PyValueError::new_err(
                "Code language/style names exceed 1024 bytes",
            ));
        }
        let theme = fmn_library::CodeTheme::from_pygments_name(&style).ok_or_else(|| {
            PyValueError::new_err(format!("unsupported native Code theme: {style}"))
        })?;
        let mut overrides = fmn_library::Code::new(text)
            .language(&language)
            .theme(theme)
            .character_overrides();
        for entry in &mut overrides {
            entry.family = None;
        }
        overrides
    } else {
        if options.contains("code_style")? {
            return Err(PyValueError::new_err(
                "Code theme requires a language declaration",
            ));
        }
        Vec::new()
    };
    let mut inherited = fmn_library::text::CharStyle::base();
    inherited.family = (!font.is_empty()).then_some(font);
    inherited.bold = flag(options, "bold", false)?;
    inherited.italic = flag(options, "italic", false)?;
    global
        .native()
        .apply_to(&mut inherited)
        .map_err(native_error)?;
    let mut line_spacing = number(options, "line_spacing", 1., true)? * inherited.size_factor;
    if let Some(height) = options.get_item("line_height")? {
        line_spacing = match configured_size(&height, "native text line height")? {
            fmn_library::text::SizeChange::Relative(factor) => factor * inherited.size_factor,
            fmn_library::text::SizeChange::Absolute(height) => {
                height / fmn_library::text::BASELINE_SKIP
            }
        };
    }
    if !line_spacing.is_finite() || line_spacing <= 0.0 || line_spacing > f64::from(f32::MAX) {
        return Err(PyValueError::new_err(
            "native text line spacing must be finite, positive and f32-representable",
        ));
    }
    let mut builder = if markup {
        fmn_library::Text::markup(text)
    } else {
        fmn_library::Text::new(text)
    }
    .font_size(number(options, "font_size", 48., true)?)
    .inherited_style(inherited)
    .align(align)
    .line_spacing(line_spacing)
    .justify(flag(options, "justify", false)?)
    .indent(number(options, "indent", 0., false)?)
    .ligatures(!flag(options, "disable_ligatures", true)?)
    .source_styles(&source_styles)
    .scoped_styles(&scoped_styles)
    .char_overrides(&code_styles);
    if options.contains("line_width")? {
        builder = builder.width(number(options, "line_width", 1., true)?);
    }
    let built = with_font_book(|book| {
        for (_, family) in &families {
            book.family(family).map_err(native_error)?;
        }
        // Validate families carried by native scopes even when those
        // ranges contain no glyphs (for example, an empty or markup range).
        for (_, fields) in &scopes {
            if let Some(family) = &fields.family {
                book.family(family).map_err(native_error)?;
            }
        }
        builder.build(book).map_err(native_error)
    })?;
    validate_text_geometry(&built.vmob)?;
    let spans: Vec<(usize, usize)> = built.layout.glyphs.iter().map(|glyph| glyph.span).collect();
    let paths: Vec<Vec<usize>> = (0..spans.len()).map(|index| vec![index]).collect();
    let mut tree = fmn_mobject::Mobject::from(built.vmob);
    if hoist_records {
        hoist_descendant_records(&mut tree, true)?;
    }
    let specs = install_native_tree(slf, factory, tree)?;
    slf.as_any().setattr("_string_sub_spans", spans)?;
    slf.as_any().setattr("_string_sub_paths", paths)?;
    Ok(specs)
}

pub(crate) fn install(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(_string_find_spans, module)?)?;
    module.add_function(wrap_pyfunction!(_string_span_selections, module)?)?;
    module.add_function(wrap_pyfunction!(_string_matching_occurrences, module)?)?;
    module.add_function(wrap_pyfunction!(_string_longest_block, module)?)?;
    module.add_function(wrap_pyfunction!(_tex_substring_path_count, module)?)?;
    module.add_function(wrap_pyfunction!(_build_styled_text, module)?)?;
    module.add_function(wrap_pyfunction!(_validate_tex_options, module)?)?;
    typesetting::install(module)?;
    table::install(module)?;
    svg_ingress::install(module)?;
    markdown::install(module)
}

/// Execute actual native text construction, regeneration, selection and frames.
///
/// Returns the number of successful unittest cases rather than a claimed
/// scenario count. Each failure preserves the Python exception and diagnostics.
///
/// # Errors
/// Returns a native text acceptance failure.
#[cfg(any(test, feature = "gauntlet"))]
pub fn run_portal_gauntlet_text_configuration() -> Result<u64, String> {
    crate::with_python_test_module("native text configuration", |py, _module, globals| {
        let code = std::ffi::CString::new(include_str!("../tests/text_authoring.py"))
            .map_err(|error| error.to_string())?;
        py.run(code.as_c_str(), Some(globals), Some(globals))
            .inspect_err(|error| error.print(py))
            .map_err(|error| error.to_string())?;
        globals
            .get_item("result")
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "text acceptance result is absent".to_owned())?
            .getattr("testsRun")
            .and_then(|count| count.extract::<u64>())
            .map_err(|error| error.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_text_configuration_and_regeneration() {
        assert_eq!(run_portal_gauntlet_text_configuration().unwrap(), 37);
    }

    #[test]
    fn text_geometry_validation_checks_every_actual_scene_coordinate() {
        use fmn_library::VMobject;

        let valid = VMobject::new().with_children(vec![VMobject::from_points(vec![[
            f64::from(f32::MAX),
            0.0,
            0.0,
        ]])]);
        assert!(validate_text_geometry(&valid).is_ok());
        Python::initialize();
        Python::attach(|_| {
            for coordinate in [f64::INFINITY, f64::NAN, f64::from(f32::MAX) * 2.0] {
                let invalid = VMobject::new()
                    .with_children(vec![VMobject::new().with_children(vec![
                        VMobject::from_points(vec![[0.0, coordinate, 0.0]]),
                    ])]);
                assert!(validate_text_geometry(&invalid).is_err());
            }
        });
    }

    #[test]
    fn configured_text_styles_admit_only_typed_fields_and_source_ranges() {
        Python::initialize();
        Python::attach(|py| {
            let globals = PyDict::new(py);
            py.run(
                c"styles = {
    'global_style': {'color': (1., 0., 0.), 'size': ('relative', 1.5)},
    'scoped_styles': [(0, 2, {'bold': True}), (2, 3, {'underline': True})]
}",
                Some(&globals),
                None,
            )
            .unwrap();
            let styles = globals.get_item("styles").unwrap().unwrap();
            let styles = styles.cast::<PyDict>().unwrap();
            let scopes = configured_scopes(styles, "éA", &mut TextStyleBudget::default()).unwrap();
            assert_eq!(scopes.len(), 2);
            assert_eq!(scopes[0].0, (0, 2));
            assert_eq!(scopes[0].1.bold, Some(true));
            assert_eq!(scopes[1].1.underline, Some(true));
            let bad = PyDict::new(py);
            bad.set_item("size", ("relative", f64::INFINITY)).unwrap();
            assert!(ConfiguredTextFields::from_py(bad.as_any()).is_err());
            bad.clear();
            bad.set_item("letter_spacing", 12).unwrap();
            assert!(ConfiguredTextFields::from_py(bad.as_any()).is_err());
            let invalid = PyDict::new(py);
            let fields = PyDict::new(py);
            fields.set_item("bold", true).unwrap();
            invalid
                .set_item(
                    "scoped_styles",
                    PyList::new(py, [(1usize, 2usize, fields)]).unwrap(),
                )
                .unwrap();
            assert!(configured_scopes(&invalid, "éA", &mut TextStyleBudget::default()).is_err());
            let excess = PyDict::new(py);
            excess
                .set_item(
                    "scoped_styles",
                    PyList::new(
                        py,
                        (0..MAX_ITEMS + 1).map(|_| (0usize, 1usize, PyDict::new(py))),
                    )
                    .unwrap(),
                )
                .unwrap();
            assert!(configured_scopes(&excess, "A", &mut TextStyleBudget::default()).is_err());
        });
    }

    #[test]
    fn string_span_frontend_converts_unicode_and_preserves_native_ordinals() {
        let source = "é + é";
        assert_eq!(_string_find_spans(source, "é"), [(0, 1), (4, 5)]);
        assert_eq!(
            _string_find_spans(source, ""),
            [(0, 0), (1, 1), (2, 2), (3, 3), (4, 4), (5, 5)]
        );
        // Painter order is deliberately different from source order.
        let spans = vec![(5, 7), (3, 4), (0, 2)];
        assert_eq!(
            _string_span_selections(source, spans.clone(), vec![(0, 2), (5, 7), (0, 7)]).unwrap(),
            [vec![2], vec![0], vec![0, 1, 2]]
        );
        assert_eq!(
            _string_matching_occurrences(source, spans, "é", vec![false, false, true]).unwrap(),
            [vec![0]]
        );
    }

    #[test]
    fn matching_refuses_partial_native_parts_but_respects_prior_claims() {
        Python::initialize();
        Python::attach(|_| {
            assert!(_string_span_selections("é", vec![(0, 1)], vec![(0, 2)]).is_err());
            assert!(_string_span_selections("é", vec![(0, 2)], vec![(0, 1)]).is_err());
            assert!(_string_matching_occurrences("ab", vec![(0, 2)], "a", vec![false]).is_err());
            assert!(
                _string_matching_occurrences("ab", vec![(0, 2)], "a", vec![true])
                    .unwrap()
                    .is_empty()
            );
        });
    }

    #[test]
    fn absent_tex_substrings_are_bounded_before_template_resolution() {
        Python::initialize();
        Python::attach(|_| {
            let oversized = "x".repeat(MAX_BYTES + 1);
            let error = _tex_substring_path_count(&oversized, false, "unresolved-template", "")
                .expect_err("oversized source must be refused before typesetting");
            assert!(error.to_string().contains("262144-byte source limit"));
        });
    }

    #[test]
    fn text_style_selectors_validate_native_utf8_ranges_before_layout() {
        Python::initialize();
        Python::attach(|py| {
            let source = "éA";
            let valid = PyList::new(py, [(0usize, 2usize), (2, 3)]).unwrap();
            let mut budget = TextStyleBudget::default();
            let selector = TextSelector::from_py(valid.as_any(), source, &mut budget).unwrap();
            assert!(matches!(selector, TextSelector::Ranges(ref ranges)
                if ranges == &[(0, 2), (2, 3)]));
            assert_eq!((budget.ranges, budget.work), (2, 3));
            for range in [(1usize, 2usize), (0, 1), (3, 2), (0, 4)] {
                let value = PyList::new(py, [range]).unwrap();
                let error =
                    TextSelector::from_py(value.as_any(), source, &mut TextStyleBudget::default())
                        .err()
                        .expect("invalid source bytes must be refused");
                assert!(error.to_string().contains("valid UTF-8 source byte ranges"));
            }
        });
    }

    #[test]
    fn repeated_text_style_ranges_share_the_total_work_budget() {
        Python::initialize();
        Python::attach(|py| {
            let value = PyList::new(py, [(0usize, 3usize)]).unwrap();
            let mut budget = TextStyleBudget {
                ranges: 0,
                work: MAX_STYLE_WORK - 3,
            };
            assert!(TextSelector::from_py(value.as_any(), "éA", &mut budget).is_ok());
            let error = TextSelector::from_py(value.as_any(), "éA", &mut budget)
                .err()
                .expect("a later selector cannot restart admission");
            assert!(error.to_string().contains("byte-work budget"));
            let mut ranges = TextStyleBudget {
                ranges: MAX_BYTES + 1,
                work: 0,
            };
            assert!(
                TextSelector::from_py(value.as_any(), "éA", &mut ranges)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("range budget")
            );
        });
    }

    #[test]
    fn native_derived_curve_authoring() {
        crate::with_python_test_module("native derived curves", |py, _module, globals| {
            let source = std::ffi::CString::new(include_str!("../tests/native_derived_curves.py"))
                .expect("derived curve tests contain no NUL");
            py.run(source.as_c_str(), Some(globals), Some(globals))
                .inspect_err(|error| error.print(py))
                .unwrap();
            globals
                .get_item("run_native_derived_curves")
                .unwrap()
                .unwrap()
                .call0()
                .inspect_err(|error| error.print(py))
                .unwrap();
        });
    }

    #[test]
    fn native_brace_authoring() {
        crate::with_python_test_module("native brace authoring", |py, _module, globals| {
            let source = std::ffi::CString::new(include_str!("../tests/native_brace_lifecycle.py"))
                .expect("brace tests contain no NUL");
            py.run(source.as_c_str(), Some(globals), Some(globals))
                .inspect_err(|error| error.print(py))
                .unwrap();
            globals
                .get_item("run_native_braces")
                .unwrap()
                .unwrap()
                .call0()
                .inspect_err(|error| error.print(py))
                .unwrap();
        });
    }
}
