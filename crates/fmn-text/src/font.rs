//! The font book: the bundled sovereign faces plus user faces, under the
//! D-08 policy — the bundled default renders identically on every machine,
//! user TTFs load by path, family-name lookup is a convenience that
//! **never** silently substitutes. An author may explicitly declare bounded
//! family fallbacks with [`FontBook::set_family_fallbacks`]; an undeclared
//! missing family is a named [`TextError::FontUnavailable`].
//!
//! Per-character coverage is a separate question from family selection: a
//! character the selected face has no glyph for (U+2212 MINUS SIGN in
//! Computer Modern, say) is drawn from the fixed, bundled
//! [`FontBook::glyph_fallback`] chain — Computer Modern, then the Noto Sans
//! Math symbol face, then IBM Plex Sans — and the shaped glyph records the
//! face it actually came from. Only a character no bundled face covers is a
//! [`TextError::UnmappedChar`]. The chain is compiled in, so the result is
//! still identical on every machine.

use crate::error::TextError;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

/// Maximum retained glyphs per loaded face. The independent command budget
/// also bounds fonts whose individual glyphs have unusually large outlines.
pub const GLYPH_CACHE_MAX_ENTRIES: usize = 512;
/// Maximum retained outline commands per loaded face.
pub const GLYPH_CACHE_MAX_COMMANDS: usize = 32_768;

/// Maximum explicitly declared family fallbacks in one font book.
pub const FAMILY_FALLBACK_MAX_ENTRIES: usize = 256;
/// Maximum UTF-8 bytes in either name of a family fallback, matching text styles.
pub const FAMILY_FALLBACK_MAX_NAME_BYTES: usize = 256;
/// Maximum total UTF-8 bytes in the authored keys and targets of a fallback map.
pub const FAMILY_FALLBACK_MAX_BYTES: usize = 64 * 1024;

/// Work and resident storage in a face's outline cache. These are diagnostics,
/// never scene state: eviction and scheduling cannot change geometry or spans.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GlyphCacheStats {
    /// Requests served without decoding the font's outline tables.
    pub hits: u64,
    /// Outline decode attempts (failed and deliberately uncacheable included).
    pub decodes: u64,
    /// Currently retained glyphs.
    pub entries: usize,
    /// Currently retained outline commands.
    pub commands: usize,
}

// Cache font-unit commands, not positioned paths. In particular, the midpoint
// of a line must still be computed *after* placement by QuadPath::add_line_to,
// exactly as on the uncached path. Translating a cached positioned QuadPath
// would change floating-point association and break certified output.
#[derive(Clone, Copy, Debug)]
pub(crate) enum OutlineCommand {
    Move([f64; 2]),
    Line([f64; 2]),
    Quad([f64; 2], [f64; 2]),
}

#[derive(Default)]
struct GlyphCache {
    glyphs: BTreeMap<u16, Arc<[OutlineCommand]>>,
    order: VecDeque<u16>,
    stats: GlyphCacheStats,
}

impl GlyphCache {
    fn insert(&mut self, gid: u16, commands: Arc<[OutlineCommand]>) {
        if commands.len() > GLYPH_CACHE_MAX_COMMANDS {
            return;
        }
        while self.glyphs.len() >= GLYPH_CACHE_MAX_ENTRIES
            || self.stats.commands + commands.len() > GLYPH_CACHE_MAX_COMMANDS
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.glyphs.remove(&oldest) {
                self.stats.commands -= old.len();
            }
        }
        self.stats.commands += commands.len();
        self.glyphs.insert(gid, commands);
        self.order.push_back(gid);
        self.stats.entries = self.glyphs.len();
    }
}

/// A face variant within a family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FaceKey {
    /// Bold?
    pub bold: bool,
    /// Italic?
    pub italic: bool,
}

/// One face: the parsed font plus its GPOS kerning, parsed once (CM
/// Unicode kerns through GPOS; the legacy `kern` table is consulted too).
pub struct Face {
    /// The parsed font.
    pub font: fmd_font::Font,
    gpos: fmd_font::Kerning,
    // Identity is the actual loaded face, not a family alias, requested
    // variant, character, or gid shared across different fonts. FontBook only
    // publishes immutable face references; adding a family gets a new cache.
    outlines: Mutex<GlyphCache>,
}

impl Face {
    fn new(font: fmd_font::Font) -> Self {
        let gpos = font.gpos_kerning();
        Self {
            font,
            gpos,
            outlines: Mutex::new(GlyphCache::default()),
        }
    }

    /// Diagnostic reuse counters for this actual face (aliases and variant
    /// fallbacks resolve to the same cache).
    #[must_use]
    pub fn glyph_cache_stats(&self) -> GlyphCacheStats {
        self.outlines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stats
    }

    pub(crate) fn glyph_commands(
        &self,
        gid: u16,
        ch: char,
    ) -> Result<Arc<[OutlineCommand]>, TextError> {
        let mut cache = self.outlines.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = cache.glyphs.get(&gid).cloned() {
            cache.stats.hits = cache.stats.hits.saturating_add(1);
            return Ok(hit);
        }
        // Keep the lock through this face's decode: concurrent requests for a
        // cold glyph decode once. Other faces remain independently usable.
        cache.stats.decodes = cache.stats.decodes.saturating_add(1);
        let outline = self
            .font
            .glyph_outline(gid)
            .map_err(|error| TextError::Outline {
                ch,
                what: format!("{error:?}"),
            })?;
        let mut commands = Vec::new();
        for contour in &outline.contours {
            commands.push(OutlineCommand::Move([contour.start.x, contour.start.y]));
            for segment in &contour.segments {
                commands.push(match segment {
                    fmd_font::outline::Segment::Line { to } => OutlineCommand::Line([to.x, to.y]),
                    fmd_font::outline::Segment::Quad { ctrl, to } => {
                        OutlineCommand::Quad([ctrl.x, ctrl.y], [to.x, to.y])
                    }
                });
            }
        }
        let commands: Arc<[OutlineCommand]> = commands.into();
        cache.insert(gid, Arc::clone(&commands));
        Ok(commands)
    }

    /// Kerning between two glyphs, font units: legacy `kern` table plus
    /// the GPOS `kern` feature.
    #[must_use]
    pub fn kern_units(&self, left: u16, right: u16) -> i32 {
        i32::from(self.font.kerning_between_glyphs(left, right))
            + i32::from(self.gpos.pair(left, right))
    }
}

/// One loaded family: up to four variant faces (regular required).
pub struct Family {
    /// Canonical family name.
    pub name: String,
    regular: Face,
    bold: Option<Face>,
    italic: Option<Face>,
    bold_italic: Option<Face>,
}

impl Family {
    /// The face for a variant, falling back to regular within the family
    /// (a bold request on a single-face family renders regular — the
    /// family the user named is still the family used).
    #[must_use]
    pub fn face(&self, key: FaceKey) -> &Face {
        match (key.bold, key.italic) {
            (true, true) => self
                .bold_italic
                .as_ref()
                .or(self.bold.as_ref())
                .or(self.italic.as_ref())
                .unwrap_or(&self.regular),
            (true, false) => self.bold.as_ref().unwrap_or(&self.regular),
            (false, true) => self.italic.as_ref().unwrap_or(&self.regular),
            (false, false) => &self.regular,
        }
    }
}

/// The book: families by canonical name, with the bundled set as the
/// sovereign default.
#[derive(Clone)]
pub struct FontBook {
    families: Vec<Arc<Family>>,
    /// Explicit normalized requests to canonical targets. Store names, not
    /// face references: removing a user target ends its availability in this
    /// book, while older immutable book snapshots retain their own faces.
    family_fallbacks: BTreeMap<String, String>,
    /// Bundled glyph-coverage faces that are deliberately not selectable by
    /// name (the mathematics symbol face); reachable only through
    /// [`FontBook::glyph_fallback`] and [`FontBook::resolve_face`].
    coverage: Vec<Arc<Family>>,
    /// Index of the default family.
    default_ix: usize,
    /// Index of the monospace family (`<tt>`).
    mono_ix: usize,
    /// Index of the bundled sans family (the last-resort coverage face).
    sans_ix: usize,
}

/// The bundled default family's canonical name.
pub const DEFAULT_FAMILY: &str = "Computer Modern";
/// The bundled monospace family's canonical name.
pub const MONO_FAMILY: &str = "CM Typewriter";
/// The bundled sans family's canonical name.
pub const SANS_FAMILY: &str = "IBM Plex Sans";
/// The bundled mathematics symbol-fallback family's canonical name.
pub const MATH_FAMILY: &str = "Noto Sans Math";
const SELECTABLE_BUNDLED_TEXT_FAMILIES: [&str; 3] = [DEFAULT_FAMILY, MONO_FAMILY, SANS_FAMILY];
/// Every font family compiled into the sovereign Scribe bundle.
///
/// The first three families are selectable by [`FontBook`]. The fourth is
/// the curated symbol fallback consumed by the mathematics engine.
pub const BUNDLED_FONT_FAMILIES: [&str; 4] =
    [DEFAULT_FAMILY, MONO_FAMILY, SANS_FAMILY, MATH_FAMILY];

/// Verify the compiled font bundle and return its canonical family roster.
///
/// This is the runtime source of truth for capability reporting: it parses
/// all selectable text faces through [`FontBook::bundled`] and separately
/// verifies the mathematics symbol fallback, which is deliberately not a
/// general-purpose selectable text family.
///
/// # Errors
///
/// [`TextError::FontParse`] if any compiled face is corrupt.
pub fn bundled_font_inventory() -> Result<Vec<String>, TextError> {
    let _book = FontBook::bundled()?;
    fmd_font::Font::parse(fmd_font::bundled::NOTO_SANS_MATH_SYMBOLS.to_vec()).map_err(|error| {
        TextError::FontParse {
            path: "bundled:noto-sans-math-symbols".to_owned(),
            what: error.to_string(),
        }
    })?;
    Ok(BUNDLED_FONT_FAMILIES
        .iter()
        .map(|family| (*family).to_owned())
        .collect())
}

/// Every face compiled into the binary, by bundle name, with its exact
/// bytes (text faces and the mathematics fallback alike): the font input a
/// certified manifest's C6 records.
#[must_use]
pub fn bundled_faces() -> &'static [(&'static str, &'static [u8])] {
    &fmd_font::bundled::ALL_FACES
}

/// Whether a configured text-family name resolves inside the compiled bundle.
///
/// Selectable text-family aliases are accepted exactly as [`FontBook::family`]
/// accepts them. The mathematics fallback is intentionally not selectable as
/// a general-purpose text family.
#[must_use]
pub fn is_bundled_text_family(name: &str) -> bool {
    let want = normalize(name);
    SELECTABLE_BUNDLED_TEXT_FAMILIES.iter().any(|canonical| {
        normalize(canonical) == want
            || aliases(canonical)
                .iter()
                .any(|alias| normalize(alias) == want)
    })
}

impl FontBook {
    /// The bundled sovereign book: Computer Modern (four variants), CM
    /// Typewriter, IBM Plex Sans (regular + bold + italics).
    ///
    /// # Errors
    ///
    /// Propagates a bundled-face parse failure (build corruption, not a
    /// runtime condition).
    pub fn bundled() -> Result<Self, TextError> {
        let parse = |bytes: &[u8], what: &str| {
            fmd_font::Font::parse(bytes.to_vec())
                .map(Face::new)
                .map_err(|e| TextError::FontParse {
                    path: format!("bundled:{what}"),
                    what: e.to_string(),
                })
        };
        let cm = Family {
            name: DEFAULT_FAMILY.to_owned(),
            regular: parse(fmd_font::bundled::CM_REGULAR, "cm-regular")?,
            bold: Some(parse(fmd_font::bundled::CM_BOLD, "cm-bold")?),
            italic: Some(parse(fmd_font::bundled::CM_ITALIC, "cm-italic")?),
            bold_italic: Some(parse(fmd_font::bundled::CM_BOLD_ITALIC, "cm-bold-italic")?),
        };
        let tt = Family {
            name: MONO_FAMILY.to_owned(),
            regular: parse(fmd_font::bundled::CM_TYPEWRITER, "cm-typewriter")?,
            bold: None,
            italic: None,
            bold_italic: None,
        };
        let sans = Family {
            name: SANS_FAMILY.to_owned(),
            regular: parse(fmd_font::bundled::PLEX_REGULAR, "plex-regular")?,
            bold: Some(parse(fmd_font::bundled::PLEX_BOLD, "plex-bold")?),
            italic: Some(parse(fmd_font::bundled::PLEX_ITALIC, "plex-italic")?),
            bold_italic: Some(parse(
                fmd_font::bundled::PLEX_BOLD_ITALIC,
                "plex-bold-italic",
            )?),
        };
        let math = Family {
            name: MATH_FAMILY.to_owned(),
            regular: parse(
                fmd_font::bundled::NOTO_SANS_MATH_SYMBOLS,
                "noto-sans-math-symbols",
            )?,
            bold: None,
            italic: None,
            bold_italic: None,
        };
        Ok(Self {
            families: vec![Arc::new(cm), Arc::new(tt), Arc::new(sans)],
            family_fallbacks: BTreeMap::new(),
            coverage: vec![Arc::new(math)],
            default_ix: 0,
            mono_ix: 1,
            sans_ix: 2,
        })
    }

    /// Configure explicit substitutes for unavailable authored family names.
    ///
    /// See [`Self::set_family_fallbacks`] for validation and lookup precedence.
    /// Cloned books share immutable faces and their outline caches; configuring
    /// this book does not change any other snapshot.
    ///
    /// # Errors
    /// [`TextError::InvalidFontFallback`] if the complete map is not admissible.
    pub fn with_family_fallbacks(
        mut self,
        fallbacks: &BTreeMap<String, String>,
    ) -> Result<Self, TextError> {
        self.set_family_fallbacks(fallbacks)?;
        Ok(self)
    }

    /// Atomically replace this book's explicit family fallback map.
    ///
    /// Real loaded families and their genuine aliases always win lookup. A
    /// fallback applies only when the requested family is unavailable. Targets
    /// must directly name a loaded family or genuine alias: neither the old
    /// nor the new fallback map can supply a target, so chains are not admitted.
    /// An empty map restores strict lookup. No fonts are loaded or discovered.
    ///
    /// Keys use the same case, whitespace, hyphen and underscore normalization
    /// as family lookup. Names must be nonempty after normalization, contain no
    /// control characters and fit [`FAMILY_FALLBACK_MAX_NAME_BYTES`]. The map
    /// is limited by [`FAMILY_FALLBACK_MAX_ENTRIES`] and
    /// [`FAMILY_FALLBACK_MAX_BYTES`]. All validation precedes publication.
    ///
    /// # Errors
    /// [`TextError::InvalidFontFallback`] names a malformed name, duplicate
    /// normalized key, unavailable target or exceeded budget. On failure the
    /// previous map and all loaded families remain unchanged.
    pub fn set_family_fallbacks(
        &mut self,
        fallbacks: &BTreeMap<String, String>,
    ) -> Result<(), TextError> {
        let invalid = |what: String| TextError::InvalidFontFallback { what };
        if fallbacks.len() > FAMILY_FALLBACK_MAX_ENTRIES {
            return Err(invalid(format!(
                "map exceeds the {FAMILY_FALLBACK_MAX_ENTRIES}-entry limit"
            )));
        }
        let mut bytes = 0usize;
        let mut resolved = BTreeMap::new();
        for (requested, target) in fallbacks {
            for (role, name) in [("requested", requested), ("target", target)] {
                if name.len() > FAMILY_FALLBACK_MAX_NAME_BYTES {
                    return Err(invalid(format!(
                        "{role} name exceeds the {FAMILY_FALLBACK_MAX_NAME_BYTES}-byte limit"
                    )));
                }
                if name.chars().any(char::is_control) || normalize(name).is_empty() {
                    return Err(invalid(format!(
                        "{role} name must contain a family name and no control characters"
                    )));
                }
                bytes += name.len();
            }
            if bytes > FAMILY_FALLBACK_MAX_BYTES {
                return Err(invalid(format!(
                    "map exceeds the {FAMILY_FALLBACK_MAX_BYTES}-byte limit"
                )));
            }
            let want = normalize(requested);
            if resolved.contains_key(&want) {
                return Err(invalid(format!(
                    "requested family '{requested}' duplicates a normalized fallback key"
                )));
            }
            let target_name = normalize(target);
            let family = self.direct_family(&target_name).ok_or_else(|| {
                invalid(format!(
                    "target '{target}' for '{requested}' is not a directly available family"
                ))
            })?;
            resolved.insert(want, family.name.clone());
        }
        self.family_fallbacks = resolved;
        Ok(())
    }

    /// Restore only the already validated fallback rules from a book snapshot.
    ///
    /// Scoped hosts use this when registrations may have changed during the
    /// scope: restoring the entire book would resurrect removed faces or lose
    /// newly registered ones. A target that has since been removed remains
    /// unavailable; this operation neither revalidates nor loads its font.
    pub fn restore_family_fallbacks(&mut self, snapshot: &Self) {
        self.family_fallbacks.clone_from(&snapshot.family_fallbacks);
    }

    /// Add a user family from font bytes (the caller reads the file; the
    /// engine owns no filesystem access — capability doctrine). The name
    /// is the family name the user will select by.
    ///
    /// # Errors
    ///
    /// [`TextError::FontFamilyConflict`] when lookup would resolve the name to
    /// an existing canonical family or alias.
    /// [`TextError::FontParse`] when the bytes are not a usable font.
    pub fn add_family(&mut self, name: &str, bytes: Vec<u8>) -> Result<(), TextError> {
        let want = normalize(name);
        if let Some(existing) = self
            .families
            .iter()
            .chain(&self.coverage)
            .find(|family| matches_normalized_name(family, &want))
        {
            return Err(TextError::FontFamilyConflict {
                requested: name.to_owned(),
                existing: existing.name.clone(),
            });
        }
        let font = fmd_font::Font::parse(bytes).map_err(|e| TextError::FontParse {
            path: name.to_owned(),
            what: e.to_string(),
        })?;
        self.families.push(Arc::new(Family {
            name: name.to_owned(),
            regular: Face::new(font),
            bold: None,
            italic: None,
            bold_italic: None,
        }));
        Ok(())
    }

    /// Select the authored family name of a standalone OpenType face, preferring
    /// its typographic family (ID 16) over its legacy family (ID 1).
    #[must_use]
    pub fn embedded_family_name(bytes: &[u8]) -> Option<String> {
        [16, 1].into_iter().find_map(|id| {
            let name = sfnt_name(bytes, id)?;
            let name = name.trim();
            (!normalize(name).is_empty() && !name.chars().any(char::is_control))
                .then(|| name.to_owned())
        })
    }

    /// Release a user family by its exact registered name. Bundled names and
    /// aliases are never removable. Existing book snapshots retain their faces.
    pub fn remove_user_family(&mut self, name: &str) {
        self.families.retain(|family| {
            family.name != name || SELECTABLE_BUNDLED_TEXT_FAMILIES.contains(&name)
        });
    }

    /// The default family.
    #[must_use]
    pub fn default_family(&self) -> &Family {
        &self.families[self.default_ix]
    }

    /// The monospace family (`<tt>`).
    #[must_use]
    pub fn mono_family(&self) -> &Family {
        &self.families[self.mono_ix]
    }

    /// Look a family up by name, case-insensitively, tolerating the
    /// common aliases of the bundled names. Real families and genuine aliases
    /// take precedence over explicit [`Self::set_family_fallbacks`] rules.
    /// An undeclared miss is the named capability-style error.
    ///
    /// # Errors
    ///
    /// [`TextError::FontUnavailable`] naming the request and the roster.
    pub fn family(&self, name: &str) -> Result<&Family, TextError> {
        let want = normalize(name);
        let hit = self.direct_family(&want).or_else(|| {
            let target = self.family_fallbacks.get(&want)?;
            self.families
                .iter()
                .find(|family| family.name == *target)
                .map(Arc::as_ref)
        });
        hit.ok_or_else(|| TextError::FontUnavailable {
            family: name.to_owned(),
            available: self.families.iter().map(|f| f.name.clone()).collect(),
        })
    }

    fn direct_family(&self, normalized_name: &str) -> Option<&Family> {
        self.families
            .iter()
            .find(|family| matches_normalized_name(family, normalized_name))
            .map(Arc::as_ref)
    }

    /// The face a shaped glyph's [`FaceSel`](crate::shape::FaceSel) names:
    /// a selectable family (genuine aliases tolerated) or one of the bundled
    /// coverage faces [`FontBook::glyph_fallback`] can hand out. Explicit
    /// family fallback rules do not apply: the glyph id already belongs to its
    /// resolved face and cannot be reinterpreted through another font after a
    /// registration ends. Use this, not [`FontBook::family`], to turn a
    /// laid-out glyph back into its outline and metrics.
    ///
    /// # Errors
    ///
    /// [`TextError::FontUnavailable`] when neither resolves.
    pub fn resolve_face(&self, family: &str, key: FaceKey) -> Result<&Face, TextError> {
        if let Some(coverage) = self.coverage.iter().find(|f| f.name == family) {
            return Ok(coverage.face(key));
        }
        self.direct_family(&normalize(family))
            .map(|family| family.face(key))
            .ok_or_else(|| TextError::FontUnavailable {
                family: family.to_owned(),
                available: self.families.iter().map(|f| f.name.clone()).collect(),
            })
    }

    /// The bundled per-character fallback for a character `primary` (the
    /// selected family's canonical name) has no glyph for: the first face in
    /// the fixed chain Computer Modern → Noto Sans Math (symbols) → IBM Plex
    /// Sans, skipping `primary` itself, whose cmap maps `ch`. Returns the
    /// covering family's canonical name and the glyph id in its `key`
    /// variant (the math face has only a regular variant). `None` means no
    /// bundled face covers `ch`.
    #[must_use]
    pub fn glyph_fallback(&self, primary: &str, key: FaceKey, ch: char) -> Option<(&str, u16)> {
        let chain = [
            &self.families[self.default_ix],
            &self.coverage[0],
            &self.families[self.sans_ix],
        ];
        chain
            .into_iter()
            .filter(|family| family.name != primary)
            .find_map(|family| {
                let gid = family.face(key).font.glyph_index(ch);
                (gid != 0).then_some((family.name.as_str(), gid))
            })
    }

    /// The family names the book can serve.
    #[must_use]
    pub fn available(&self) -> Vec<String> {
        self.families.iter().map(|f| f.name.clone()).collect()
    }
}

/// Read an OpenType naming record without leaving the declared name table.
/// Prefer Windows US English, Unicode, other Windows Unicode, then ASCII
/// Macintosh Roman. An invalid or absent record has no usable name.
#[must_use]
pub fn sfnt_name(bytes: &[u8], id: u16) -> Option<String> {
    fn word(data: &[u8], at: usize) -> Option<u16> {
        Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?))
    }
    fn offset(data: &[u8], at: usize) -> Option<usize> {
        usize::try_from(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?)).ok()
    }

    let tables = usize::from(word(bytes, 4)?);
    let record = bytes
        .get(12..12 + tables * 16)?
        .as_chunks::<16>()
        .0
        .iter()
        .find(|record| &record[..4] == b"name")?;
    let start = offset(record, 8)?;
    let table = bytes.get(start..start.checked_add(offset(record, 12)?)?)?;
    let count = usize::from(word(table, 2)?);
    let string_start = usize::from(word(table, 4)?);
    let records = table.get(6..6 + count * 12)?;
    if string_start < 6 + records.len() || word(table, 0)? > 1 {
        return None;
    }
    let strings = table.get(string_start..)?;
    // Remember only slices while choosing; a large table of aliases does
    // not cause repeated allocations or copies of the backing strings.
    let mut best = None;
    for record in records.as_chunks::<12>().0 {
        if word(record, 6)? != id {
            continue;
        }
        let platform = word(record, 0)?;
        let encoding = word(record, 2)?;
        let rank = match (platform, encoding, word(record, 4)?) {
            (3, 0 | 1 | 10, 0x0409) => 0,
            (0, _, _) => 1,
            (3, 0 | 1 | 10, _) => 2,
            (1, 0, _) => 3,
            _ => continue,
        };
        if best.is_some_and(|(prior, _)| prior <= rank) {
            continue;
        }
        let at = usize::from(word(record, 10)?);
        let len = usize::from(word(record, 8)?);
        let Some(raw) = strings.get(at..at + len) else {
            continue;
        };
        if raw.is_empty() || (rank < 3 && len % 2 != 0) {
            continue;
        }
        best = Some((rank, raw));
        if rank == 0 {
            break;
        }
    }
    let (rank, raw) = best?;
    if rank == 3 {
        return raw
            .is_ascii()
            .then(|| String::from_utf8_lossy(raw).into_owned());
    }
    char::decode_utf16(
        raw.as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_be_bytes),
    )
    .collect::<Result<String, _>>()
    .ok()
}

fn normalize(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
        .flat_map(char::to_lowercase)
        .collect()
}

fn matches_normalized_name(family: &Family, want: &str) -> bool {
    normalize(&family.name) == want
        || aliases(&family.name)
            .iter()
            .any(|alias| normalize(alias) == want)
}

fn aliases(canonical: &str) -> &'static [&'static str] {
    match canonical {
        DEFAULT_FAMILY => &["CMU Serif", "Computer Modern Roman", "cmr"],
        MONO_FAMILY => &["Computer Modern Typewriter", "CMU Typewriter Text"],
        SANS_FAMILY => &["Plex Sans", "IBM Plex"],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BUNDLED_FONT_FAMILIES, GLYPH_CACHE_MAX_COMMANDS, GLYPH_CACHE_MAX_ENTRIES, GlyphCache,
        OutlineCommand, bundled_font_inventory, is_bundled_text_family,
    };
    use std::sync::Arc;

    #[test]
    fn glyph_cache_evicts_by_both_budgets_and_keeps_borrowed_outlines_alive() {
        let mut cache = GlyphCache::default();
        let small: Arc<[OutlineCommand]> = vec![OutlineCommand::Move([0.0, 0.0])].into();
        for gid in 0..=GLYPH_CACHE_MAX_ENTRIES {
            cache.insert(u16::try_from(gid).unwrap(), Arc::clone(&small));
        }
        assert_eq!(cache.stats.entries, GLYPH_CACHE_MAX_ENTRIES);
        assert_eq!(cache.stats.commands, GLYPH_CACHE_MAX_ENTRIES);
        assert!(!cache.glyphs.contains_key(&0));
        let retained = Arc::clone(cache.glyphs.get(&1).unwrap());
        let large: Arc<[OutlineCommand]> =
            vec![OutlineCommand::Move([1.0, 2.0]); GLYPH_CACHE_MAX_COMMANDS].into();
        cache.insert(1000, large);
        assert_eq!(cache.stats.entries, 1);
        assert_eq!(cache.stats.commands, GLYPH_CACHE_MAX_COMMANDS);
        assert_eq!(retained.len(), 1);
        let oversized: Arc<[OutlineCommand]> =
            vec![OutlineCommand::Move([1.0, 2.0]); GLYPH_CACHE_MAX_COMMANDS + 1].into();
        cache.insert(1001, oversized);
        assert!(!cache.glyphs.contains_key(&1001));
        assert_eq!(cache.stats.entries, 1);
        assert_eq!(cache.stats.commands, GLYPH_CACHE_MAX_COMMANDS);
    }

    #[test]
    fn bundled_inventory_verifies_text_and_math_families() -> Result<(), crate::TextError> {
        let inventory = bundled_font_inventory()?;
        assert_eq!(
            inventory,
            BUNDLED_FONT_FAMILIES
                .iter()
                .map(|family| (*family).to_owned())
                .collect::<Vec<_>>()
        );
        assert!(is_bundled_text_family("CMU Serif"));
        assert!(!is_bundled_text_family("noto_sans-math"));
        assert!(!is_bundled_text_family("Host Font That Is Not Registered"));
        Ok(())
    }
}

/// Per-glyph metrics in ems of the face's design size.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct GlyphMetrics {
    /// Advance width.
    pub advance: f64,
    /// Ink extent above the baseline.
    pub height: f64,
    /// Ink extent below the baseline, positive.
    pub depth: f64,
}

/// Measure a glyph in ems.
#[must_use]
pub fn glyph_metrics(face: &Face, gid: u16) -> GlyphMetrics {
    let font = &face.font;
    let upm = f64::from(font.units_per_em.max(1));
    let advance = f64::from(font.advance_width(gid)) / upm;
    let (height, depth) = font.glyph_bbox(gid).map_or((0.0, 0.0), |bbox| {
        (
            f64::from(bbox[3]).max(0.0) / upm,
            (-f64::from(bbox[1])).max(0.0) / upm,
        )
    });
    GlyphMetrics {
        advance,
        height,
        depth,
    }
}

/// Kerning between two glyphs of one face, in ems (legacy kern table plus
/// the GPOS kern feature).
#[must_use]
pub fn kern_em(face: &Face, left: u16, right: u16) -> f64 {
    let upm = f64::from(face.font.units_per_em.max(1));
    f64::from(face.kern_units(left, right)) / upm
}
