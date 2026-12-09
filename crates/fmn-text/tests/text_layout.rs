//! fm-u1u acceptance: shaping fixtures (kerning, ligatures on/off), line
//! breaking under manim's width semantics, markup goldens with precise
//! diagnostics, the t2c-family maps via span containment, submobject
//! indexing per the Reference's conventions, and the QuadPath output seam.

use fmn_core::color::Srgb;
use fmn_text::layout::{BASELINE_SKIP, layout_text_with_style};
use fmn_text::maps::{ScopedStyle, SizeChange, SourceSelector, SourceStyle, StyleFields};
use fmn_text::markup::{
    CharStyle, parse_markup_with_scoped_styles, plain_chars_with_scoped_styles,
};
use fmn_text::{
    Align, FontBook, LineBreaker, StyleMaps, TextError, TextLayout, TextRequest, glyph_quadpath,
    layout_text,
};
use std::collections::BTreeMap;

fn book() -> FontBook {
    FontBook::bundled().expect("bundled fonts parse")
}

fn lay(book: &FontBook, req: &TextRequest<'_>) -> TextLayout {
    layout_text(book, req).unwrap_or_else(|e| panic!("`{}` failed: {e}", req.text))
}

fn plain(book: &FontBook, text: &str) -> TextLayout {
    lay(book, &TextRequest::plain(text))
}

const EPS: f64 = 1e-9;

// ── Shaping ─────────────────────────────────────────────────────────────

#[test]
fn kerning_applies_within_runs() {
    let book = book();
    // Find a kerned pair among common candidates in bundled CM; assert the
    // laid-out width is exactly advance+kern+advance for that pair.
    let candidates = ["AV", "VA", "To", "Ta", "Yo", "AW", "LT"];
    let mut kerned = None;
    for pair in candidates {
        let l = plain(&book, pair);
        assert_eq!(l.glyphs.len(), 2);
        let isolated: f64 = pair
            .chars()
            .map(|c| {
                let s = c.to_string();
                plain(&book, &s).width
            })
            .sum();
        if (l.width - isolated).abs() > 1e-6 {
            kerned = Some((pair, l.width - isolated));
            break;
        }
    }
    let (pair, delta) = kerned.expect("bundled CM kerns at least one candidate pair");
    assert!(delta.abs() > 1e-6, "{pair} kern {delta}");
}

#[test]
fn ligatures_are_off_by_default_and_opt_in() {
    let book = book();
    let off = plain(&book, "fi");
    assert_eq!(off.glyphs.len(), 2, "the familiar manim look: no ligature");
    assert_eq!(off.glyphs[0].span, (0, 1));
    assert_eq!(off.glyphs[1].span, (1, 2));
    let mut req = TextRequest::plain("fi");
    req.ligatures = true;
    let on = lay(&book, &req);
    assert!(on.glyphs.len() <= 2);
    if on.glyphs.len() == 1 {
        // The ligature covers its whole character range (§11.3).
        assert_eq!(on.glyphs[0].span, (0, 2));
        assert_eq!(on.glyphs[0].cluster_len, 2);
    }
}

#[test]
fn unmapped_characters_are_named_errors() {
    let book = book();
    let err = layout_text(&book, &TextRequest::plain("ok \u{10FFFD} bad")).unwrap_err();
    match err {
        TextError::UnmappedChar { ch, .. } => assert_eq!(ch, '\u{10FFFD}'),
        other => panic!("expected UnmappedChar, got {other}"),
    }
}

/// GH #2: bundled Computer Modern has no U+2212 MINUS SIGN. The character
/// is drawn from the bundled fallback chain (the Noto Sans Math symbol
/// face), keeps its span and submobject slot, and is a real, wider glyph
/// than the ASCII hyphen-minus beside it.
#[test]
fn characters_missing_from_the_selected_face_fall_back_to_bundled_faces() {
    let book = book();
    let text = "-2.6 GW and \u{2212}2.6 GW";
    let l = plain(&book, text);
    let minus_at = text.find('\u{2212}').unwrap();
    let minus = l
        .glyphs
        .iter()
        .find(|g| g.ch == '\u{2212}')
        .expect("U+2212 is laid out");
    assert_eq!(minus.face.family, fmn_text::MATH_FAMILY);
    assert_eq!(minus.span, (minus_at, minus_at + '\u{2212}'.len_utf8()));
    let hyphen = &l.glyphs[0];
    assert_eq!(hyphen.ch, '-');
    assert_eq!(hyphen.face.family, fmn_text::DEFAULT_FAMILY);
    // Every other glyph stays in the selected face.
    assert!(
        l.glyphs
            .iter()
            .filter(|g| g.ch != '\u{2212}')
            .all(|g| g.face.family == fmn_text::DEFAULT_FAMILY)
    );
    // The fallback glyph has a real outline and advance, resolvable through
    // the book, and the true minus is wider than the hyphen.
    let minus_path = glyph_quadpath(&book, minus).expect("fallback outline");
    let hyphen_path = glyph_quadpath(&book, hyphen).expect("hyphen outline");
    let width = |p: &fmn_geom::QuadPath| {
        let xs = p.points().iter().map(|v| v[0]);
        xs.clone().fold(f64::NEG_INFINITY, f64::max) - xs.fold(f64::INFINITY, f64::min)
    };
    assert!(!minus_path.points().is_empty());
    assert!(
        width(&minus_path) > width(&hyphen_path),
        "true minus {} vs hyphen {}",
        width(&minus_path),
        width(&hyphen_path)
    );
    // The math axis: the minus sits clearly above the baseline.
    let mid_y = {
        let ys: Vec<f64> = minus_path.points().iter().map(|v| v[1]).collect();
        let lo = ys.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        (lo + hi) / 2.0 - minus.y
    };
    assert!((0.2..0.35).contains(&mid_y), "minus centre {mid_y} em");
    // Identical text laid out twice is identical (the chain is compiled in).
    assert_eq!(plain(&book, text), l);
}

#[test]
fn fallback_applies_to_explicit_families_and_is_not_selectable() {
    let book = book();
    // Explicit family (t2f) without the character: the chain still covers it,
    // and the covering face is recorded.
    let mut req = TextRequest::plain("a\u{2212}b");
    let binding = [("a\u{2212}b", "CM Typewriter")];
    req.maps = StyleMaps {
        t2f: &binding,
        ..StyleMaps::default()
    };
    let l = lay(&book, &req);
    let families: Vec<&str> = l.glyphs.iter().map(|g| g.face.family.as_str()).collect();
    assert_eq!(
        families,
        [
            fmn_text::MONO_FAMILY,
            fmn_text::MATH_FAMILY,
            fmn_text::MONO_FAMILY
        ]
    );
    // The chain's last resort: U+00BD VULGAR FRACTION ONE HALF is in neither
    // the Computer Modern subset nor the math symbol face, only Plex Sans.
    let half = plain(&book, "1\u{00BD}");
    assert_eq!(half.glyphs[0].face.family, fmn_text::DEFAULT_FAMILY);
    assert_eq!(half.glyphs[1].face.family, fmn_text::SANS_FAMILY);
    assert!(glyph_quadpath(&book, &half.glyphs[1]).is_ok());
    // The math face stays a coverage face, never a selectable family.
    assert!(book.family(fmn_text::MATH_FAMILY).is_err());
    let mut book = book;
    let conflict = book
        .add_family(
            fmn_text::MATH_FAMILY,
            fmd_font::bundled::CM_TYPEWRITER.to_vec(),
        )
        .unwrap_err();
    assert!(matches!(conflict, TextError::FontFamilyConflict { .. }));
}

// ── Font policy (D-08)──────────────────────────────────────────────────

#[test]
fn missing_family_is_a_named_capability_error_not_a_substitution() {
    let book = book();
    let mut req = TextRequest::plain("hi");
    let maps_binding = [("hi", "Comic Sans")];
    req.maps = StyleMaps {
        t2f: &maps_binding,
        ..StyleMaps::default()
    };
    let err = layout_text(&book, &req).unwrap_err();
    match err {
        TextError::FontUnavailable { family, available } => {
            assert_eq!(family, "Comic Sans");
            assert!(available.iter().any(|f| f == "Computer Modern"));
        }
        other => panic!("expected FontUnavailable, got {other}"),
    }
}

#[test]
fn bundled_family_aliases_resolve() {
    let book = book();
    assert!(book.family("computer modern").is_ok());
    assert!(book.family("CMU Serif").is_ok());
    assert!(book.family("ibm-plex-sans").is_ok());
    assert!(book.family("Papyrus").is_err());
}

fn family_fallbacks(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|&(requested, target)| (requested.to_owned(), target.to_owned()))
        .collect()
}

#[test]
fn declared_family_fallbacks_share_native_layout_and_outlines_for_maps_and_markup() {
    let strict = book();
    let mapped = strict
        .clone()
        .with_family_fallbacks(&family_fallbacks(&[
            ("Roboto", "Plex Sans"),
            ("Consolas", "CMU Typewriter Text"),
        ]))
        .unwrap();
    assert!(
        strict.family("Roboto").is_err(),
        "configuration is scoped to its book"
    );
    assert_eq!(
        mapped.available(),
        strict.available(),
        "fallbacks are not installed fonts"
    );

    let authored_maps = [("AV fi", "ro_bo-to"), ("mono", "Consolas")];
    let native_maps = [("AV fi", "IBM Plex Sans"), ("mono", "CM Typewriter")];
    let mut authored = TextRequest::plain("AV fi and mono");
    authored.maps.t2f = &authored_maps;
    authored.ligatures = true;
    let mut native = authored.clone();
    native.maps.t2f = &native_maps;
    let actual = lay(&mapped, &authored);
    let expected = lay(&strict, &native);
    assert_eq!(
        actual, expected,
        "resolved faces, spans, metrics and layout agree"
    );
    for (actual, expected) in actual.glyphs.iter().zip(&expected.glyphs) {
        assert_eq!(
            glyph_quadpath(&mapped, actual).unwrap().points(),
            glyph_quadpath(&strict, expected).unwrap().points()
        );
    }

    let source = r#"<span font_family="Roboto"><b><i>AV fi</i></b></span><span font_family="Consolas"> mono</span>"#;
    let canonical = source
        .replace("Roboto", "IBM Plex Sans")
        .replace("Consolas", "CM Typewriter");
    let actual = lay(&mapped, &TextRequest::markup(source));
    let expected = lay(&strict, &TextRequest::markup(&canonical));
    assert_eq!(actual.width, expected.width);
    assert_eq!(actual.glyphs.len(), expected.glyphs.len());
    for (actual, expected) in actual.glyphs.iter().zip(&expected.glyphs) {
        assert_eq!(actual.face, expected.face);
        assert_eq!(&source[actual.span.0..actual.span.1], actual.ch.to_string());
        assert_eq!(
            glyph_quadpath(&mapped, actual).unwrap().points(),
            glyph_quadpath(&strict, expected).unwrap().points()
        );
    }

    let mut uncovered = TextRequest::plain("\u{4E2D}");
    let maps = [("\u{4E2D}", "Roboto")];
    uncovered.maps.t2f = &maps;
    assert!(matches!(
        layout_text(&mapped, &uncovered),
        Err(TextError::UnmappedChar {
            ch: '\u{4E2D}',
            span: (0, 3)
        })
    ));
}

#[test]
fn declared_family_fallbacks_never_override_real_registered_families_or_aliases() {
    let mut mapped = book()
        .with_family_fallbacks(&family_fallbacks(&[
            ("Roboto", "Plex Sans"),
            ("Computer Modern", "Plex Sans"),
            ("CMU Serif", "Plex Sans"),
        ]))
        .unwrap();
    assert_eq!(mapped.family("Roboto").unwrap().name, "IBM Plex Sans");
    assert_eq!(
        mapped.family("Computer Modern").unwrap().name,
        "Computer Modern"
    );
    assert_eq!(mapped.family("cmu_serif").unwrap().name, "Computer Modern");

    mapped
        .add_family("RoBoTo", fmd_font::bundled::CM_TYPEWRITER.to_vec())
        .unwrap();
    assert_eq!(mapped.family("ro-boto").unwrap().name, "RoBoTo");
    let mut request = TextRequest::plain("o");
    let maps = [("o", "Roboto")];
    request.maps.t2f = &maps;
    let previous = lay(&mapped, &request);
    let original_outline = glyph_quadpath(&mapped, &previous.glyphs[0]).unwrap();
    let retained = mapped.clone();
    mapped.remove_user_family("RoBoTo");
    assert_eq!(mapped.family("Roboto").unwrap().name, "IBM Plex Sans");
    assert_eq!(retained.family("Roboto").unwrap().name, "RoBoTo");
    assert_eq!(
        lay(&mapped, &request).glyphs[0].face.family,
        "IBM Plex Sans"
    );
    assert!(
        matches!(
            glyph_quadpath(&mapped, &previous.glyphs[0]),
            Err(TextError::FontUnavailable { ref family, .. }) if family == "RoBoTo"
        ),
        "a shaped glyph id cannot be reinterpreted after its face leaves"
    );
    assert_eq!(
        glyph_quadpath(&retained, &previous.glyphs[0])
            .unwrap()
            .points(),
        original_outline.points()
    );
}

#[test]
fn invalid_family_fallback_maps_fail_atomically_and_never_follow_other_rules() {
    let mut mapped = book()
        .with_family_fallbacks(&family_fallbacks(&[("Roboto", "IBM Plex Sans")]))
        .unwrap();
    let initial_families = mapped.available();
    let invalid = [
        family_fallbacks(&[("", "IBM Plex Sans")]),
        family_fallbacks(&[(" -_ ", "IBM Plex Sans")]),
        family_fallbacks(&[("Bad\nName", "IBM Plex Sans")]),
        family_fallbacks(&[("Valid", "IBM Plex Sans\0")]),
        family_fallbacks(&[("Valid", "")]),
        BTreeMap::from([("é".repeat(129), "IBM Plex Sans".to_owned())]),
        BTreeMap::from([("Valid".to_owned(), "x".repeat(257))]),
        family_fallbacks(&[("Roboto", "IBM Plex Sans"), ("ro_bo-to", "Computer Modern")]),
        family_fallbacks(&[("A New", "Computer Modern"), ("Z Bad", "Not Installed")]),
        family_fallbacks(&[("Another", "Roboto")]),
        family_fallbacks(&[("New", "Indirect"), ("Indirect", "IBM Plex Sans")]),
        family_fallbacks(&[("Ghost", "Ghost")]),
        family_fallbacks(&[("Symbols", "Noto Sans Math")]),
    ];
    for invalid in invalid {
        let error = mapped.set_family_fallbacks(&invalid).unwrap_err();
        assert!(
            matches!(error, TextError::InvalidFontFallback { .. }),
            "{error}"
        );
        assert_eq!(mapped.family("Roboto").unwrap().name, "IBM Plex Sans");
        assert!(
            mapped.family("A New").is_err(),
            "a valid prefix was not published"
        );
        assert_eq!(mapped.available(), initial_families);
    }
    mapped.set_family_fallbacks(&BTreeMap::new()).unwrap();
    assert!(
        mapped.family("Roboto").is_err(),
        "an empty map restores strict lookup"
    );
}

#[test]
fn declared_family_fallbacks_enforce_entry_and_byte_budgets() {
    use fmn_text::font::{FAMILY_FALLBACK_MAX_ENTRIES, FAMILY_FALLBACK_MAX_NAME_BYTES};
    let mut mapped = book();
    let entries: BTreeMap<_, _> = (0..FAMILY_FALLBACK_MAX_ENTRIES)
        .map(|i| (format!("Legacy {i:03}"), "IBM Plex Sans".to_owned()))
        .collect();
    mapped.set_family_fallbacks(&entries).unwrap();
    assert_eq!(mapped.family("Legacy 255").unwrap().name, "IBM Plex Sans");
    let mut too_many = entries;
    too_many.insert("One Too Many".to_owned(), "Computer Modern".to_owned());
    assert!(matches!(
        mapped.set_family_fallbacks(&too_many),
        Err(TextError::InvalidFontFallback { .. })
    ));
    let too_large: BTreeMap<_, _> = (0..FAMILY_FALLBACK_MAX_ENTRIES)
        .map(|i| {
            (
                format!("{i:03}{}", "x".repeat(FAMILY_FALLBACK_MAX_NAME_BYTES - 3)),
                "IBM Plex Sans".to_owned(),
            )
        })
        .collect();
    assert!(matches!(
        mapped.set_family_fallbacks(&too_large),
        Err(TextError::InvalidFontFallback { .. })
    ));
    assert_eq!(mapped.family("Legacy 255").unwrap().name, "IBM Plex Sans");
}

#[test]
fn restoring_family_fallback_scope_preserves_live_font_registration_lifetimes() {
    let mut mapped = book();
    mapped
        .add_family("Project Face", fmd_font::bundled::CM_REGULAR.to_vec())
        .unwrap();
    mapped
        .set_family_fallbacks(&family_fallbacks(&[("Title", "Project Face")]))
        .unwrap();
    let outer = mapped.clone();
    let mut request = TextRequest::plain("AV");
    let maps = [("AV", "Title")];
    request.maps.t2f = &maps;
    let previous = lay(&outer, &request);
    let original_outline = glyph_quadpath(&outer, &previous.glyphs[0]).unwrap();
    mapped
        .set_family_fallbacks(&family_fallbacks(&[("Code", "CM Typewriter")]))
        .unwrap();
    mapped.remove_user_family("Project Face");
    mapped
        .add_family("Later Face", fmd_font::bundled::PLEX_REGULAR.to_vec())
        .unwrap();

    mapped.restore_family_fallbacks(&outer);
    assert!(
        mapped.family("Title").is_err(),
        "scope exit cannot resurrect a removed target"
    );
    assert!(mapped.family("Code").is_err(), "the inner map has ended");
    assert_eq!(mapped.family("Later Face").unwrap().name, "Later Face");
    assert_eq!(outer.family("Title").unwrap().name, "Project Face");
    mapped
        .add_family("PROJECT FACE", fmd_font::bundled::CM_BOLD.to_vec())
        .unwrap();
    assert_eq!(mapped.family("Project Face").unwrap().name, "PROJECT FACE");
    assert_eq!(mapped.family("Title").unwrap().name, "PROJECT FACE");
    let current = lay(&mapped, &request);
    assert!(
        current
            .glyphs
            .iter()
            .all(|glyph| glyph.face.family == "PROJECT FACE")
    );
    assert_ne!(
        glyph_quadpath(&mapped, &current.glyphs[0])
            .unwrap()
            .points(),
        original_outline.points()
    );
    assert_eq!(
        glyph_quadpath(&outer, &previous.glyphs[0])
            .unwrap()
            .points(),
        original_outline.points()
    );
}

#[test]
fn user_family_registration_refuses_unselectable_names() {
    let bytes = fmd_font::bundled::CM_TYPEWRITER.to_vec();
    let mut book = book();
    let initial_families = book.available();

    for (name, font_bytes) in [
        ("computer-modern", Vec::new()),
        ("CMU Serif", bytes.clone()),
    ] {
        let error = book.add_family(name, font_bytes).unwrap_err();
        match error {
            TextError::FontFamilyConflict {
                requested,
                existing,
            } => {
                assert_eq!(requested, name);
                assert_eq!(existing, "Computer Modern");
            }
            other => std::panic::panic_any(format!("expected FontFamilyConflict, got {other}")),
        }
        assert_eq!(book.available(), initial_families);
    }

    book.add_family("My Face", bytes.clone())
        .expect("a distinct family is admitted");
    assert_eq!(book.family("my_face").unwrap().name, "My Face");
    let duplicate = book.add_family("my face", Vec::new()).unwrap_err();
    assert!(matches!(
        duplicate,
        TextError::FontFamilyConflict {
            ref requested,
            ref existing,
        } if requested == "my face" && existing == "My Face"
    ));
    assert_eq!(book.available().len(), initial_families.len() + 1);

    let malformed = book
        .add_family("Broken Face", bytes[..32].to_vec())
        .unwrap_err();
    assert!(matches!(
        malformed,
        TextError::FontParse { ref path, .. } if path == "Broken Face"
    ));
}

// ── Line breaking (manim width semantics) ───────────────────────────────

#[test]
fn newlines_always_break() {
    let book = book();
    let l = plain(&book, "ab\ncd");
    assert_eq!(l.lines.len(), 2);
    assert!((l.lines[0].baseline - 0.0).abs() < EPS);
    assert!((l.lines[1].baseline + BASELINE_SKIP).abs() < EPS);
    assert_eq!(l.glyphs[0].line, 0);
    assert_eq!(l.glyphs[2].line, 1);
}

#[test]
fn greedy_wrapping_fills_lines() {
    let book = book();
    let unwrapped = plain(&book, "aa bb cc");
    // A measure that fits "aa bb" but not "aa bb cc".
    let two_words = {
        let l = plain(&book, "aa bb");
        l.width
    };
    let mut req = TextRequest::plain("aa bb cc");
    req.width = Some(two_words + 0.05);
    let l = lay(&book, &req);
    assert_eq!(l.lines.len(), 2, "greedy: [aa bb][cc]");
    assert_eq!(l.lines[0].glyphs, (0, 4));
    assert_eq!(l.lines[1].glyphs, (4, 6));
    assert!(l.width <= unwrapped.width);
}

#[test]
fn no_width_means_no_wrapping() {
    let book = book();
    let l = plain(&book, "aa bb cc dd ee ff");
    assert_eq!(l.lines.len(), 1);
}

#[test]
fn least_badness_is_never_worse_than_greedy() {
    let book = book();
    let text = "aaa bb cc ddd ee fff g hh";
    let measure = 3.0;
    let slack_sq = |l: &TextLayout| -> f64 {
        l.lines
            .iter()
            .take(l.lines.len() - 1)
            .map(|line| {
                let s = (measure - line.width).max(0.0);
                s * s
            })
            .sum()
    };
    let mut greedy = TextRequest::plain(text);
    greedy.width = Some(measure);
    let g = lay(&book, &greedy);
    let mut lb = TextRequest::plain(text);
    lb.width = Some(measure);
    lb.breaker = LineBreaker::LeastBadness;
    let b = lay(&book, &lb);
    assert!(
        slack_sq(&b) <= slack_sq(&g) + EPS,
        "least-badness ({}) must not exceed greedy ({})",
        slack_sq(&b),
        slack_sq(&g)
    );
}

#[test]
fn alignment_and_indent_offset_lines() {
    let book = book();
    let text = "aa\nbbbb";
    let left = plain(&book, text);
    let mut center = TextRequest::plain(text);
    center.align = Align::Center;
    let c = lay(&book, &center);
    let mut right = TextRequest::plain(text);
    right.align = Align::Right;
    let r = lay(&book, &right);
    // The short first line shifts right under center/right alignment.
    assert!(c.glyphs[0].x > left.glyphs[0].x + 1e-6);
    assert!(r.glyphs[0].x > c.glyphs[0].x + 1e-6);
    // Indent moves only the first line.
    let mut ind = TextRequest::plain(text);
    ind.indent = 0.5;
    let i = lay(&book, &ind);
    assert!((i.glyphs[0].x - (left.glyphs[0].x + 0.5)).abs() < EPS);
    let first_of_line2 = i.lines[1].glyphs.0;
    assert!((i.glyphs[first_of_line2].x - 0.0).abs() < EPS);
}

#[test]
fn justification_stretches_interword_spaces_except_the_last_line() {
    let book = book();
    let mut req = TextRequest::plain("aa bb cc dd ee");
    let two = plain(&book, "aa bb").width;
    req.width = Some(two + 0.4);
    req.justify = true;
    let l = lay(&book, &req);
    assert!(l.lines.len() >= 2);
    // Every justified line ends at the measure.
    for line in &l.lines[..l.lines.len() - 1] {
        assert!(
            (line.width - (two + 0.4)).abs() < 1e-6,
            "justified line width {} vs measure {}",
            line.width,
            two + 0.4
        );
    }
    // The last line stays natural (shorter).
    assert!(l.lines[l.lines.len() - 1].width < two + 0.4 - 1e-6);
}

#[test]
fn line_spacing_scales_the_baseline_skip() {
    let book = book();
    let mut req = TextRequest::plain("a\nb");
    req.line_spacing = 1.5;
    let l = lay(&book, &req);
    assert!((l.lines[1].baseline + BASELINE_SKIP * 1.5).abs() < EPS);
}

// ── Markup ──────────────────────────────────────────────────────────────

#[test]
fn markup_styles_resolve_to_faces_and_sizes() {
    let book = book();
    let l = lay(&book, &TextRequest::markup("<b>a</b>b<i>c</i>"));
    assert_eq!(l.glyphs.len(), 3);
    assert!(l.glyphs[0].face.key.bold && !l.glyphs[0].face.key.italic);
    assert!(!l.glyphs[1].face.key.bold);
    assert!(l.glyphs[2].face.key.italic);
    let l = lay(&book, &TextRequest::markup("<big>a</big>a<small>a</small>"));
    assert!((l.glyphs[0].size - 1.2).abs() < EPS);
    assert!((l.glyphs[1].size - 1.0).abs() < EPS);
    assert!((l.glyphs[2].size - 5.0 / 6.0).abs() < EPS);
}

#[test]
fn scripts_shift_the_baseline() {
    let book = book();
    let l = lay(&book, &TextRequest::markup("x<sup>2</sup><sub>i</sub>"));
    assert!((l.glyphs[0].y - 0.0).abs() < EPS);
    assert!(l.glyphs[1].y > 0.2, "sup raised: {}", l.glyphs[1].y);
    assert!(l.glyphs[2].y < -0.05, "sub lowered: {}", l.glyphs[2].y);
    assert!(l.glyphs[1].size < 1.0);
}

#[test]
fn span_colors_and_tt_apply() {
    let book = book();
    let l = lay(
        &book,
        &TextRequest::markup(r##"<span foreground="#FF0000">r</span><tt>m</tt>"##),
    );
    let red = l.glyphs[0].fill.expect("colored");
    assert_eq!(red.to_hex().to_uppercase(), "#FF0000");
    assert_eq!(l.glyphs[1].face.family, fmn_text::MONO_FAMILY);
}

#[test]
fn underline_and_strike_produce_decorations() {
    let book = book();
    let l = lay(&book, &TextRequest::markup("<u>ab</u> <s>c</s>"));
    assert_eq!(l.decorations.len(), 2);
    assert!(l.decorations[0].y < 0.0, "underline below the baseline");
    assert!(l.decorations[1].y > 0.0, "strike above the baseline");
    assert_eq!(l.decorations[0].span, (3, 5));
}

#[test]
fn entities_decode_with_whole_entity_spans() {
    let book = book();
    let l = lay(&book, &TextRequest::markup("&amp;&#65;"));
    assert_eq!(l.glyphs[0].ch, '&');
    assert_eq!(l.glyphs[0].span, (0, 5));
    assert_eq!(l.glyphs[1].ch, 'A');
    assert_eq!(l.glyphs[1].span, (5, 10));
}

#[test]
fn malformed_markup_diagnostics_carry_line_and_column() {
    let book = book();
    let cases: &[(&str, &str, usize, usize)] = &[
        ("a<b>x", "never closed", 1, 6),
        ("</i>", "with nothing open", 1, 1),
        ("<b>x</i>", "closes <b>", 1, 5),
        ("ab\n<nope>x</nope>", "unknown tag", 2, 1),
        ("<span bad=\"1\">x</span>", "unknown <span> attribute", 1, 1),
        ("<b foo=\"1\">x</b>", "takes no attributes", 1, 1),
        ("a&nope;b", "unknown entity", 1, 2),
        ("a<b", "unclosed '<'", 1, 2),
    ];
    for (src, needle, line, col) in cases {
        let err = layout_text(&book, &TextRequest::markup(src)).unwrap_err();
        match err {
            TextError::Markup {
                what,
                line: l,
                col: c,
            } => {
                assert!(what.contains(needle), "`{src}`: {what}");
                assert_eq!((l, c), (*line, *col), "`{src}` position");
            }
            other => panic!("`{src}`: expected Markup error, got {other}"),
        }
    }
}

#[test]
fn tag_depth_is_bounded() {
    let book = book();
    let deep = format!("{}x{}", "<b>".repeat(40), "</b>".repeat(40));
    let err = layout_text(&book, &TextRequest::markup(&deep)).unwrap_err();
    assert!(matches!(err, TextError::Markup { ref what, .. } if what.contains("depth limit")));
}

// ── The t2c-family maps ─────────────────────────────────────────────────

#[test]
fn t2c_colors_by_source_occurrence() {
    let book = book();
    let t2c = [("bc", Srgb::from_hex("#00FF00").unwrap())];
    let mut req = TextRequest::plain("abc bc");
    req.maps = StyleMaps {
        t2c: &t2c,
        ..StyleMaps::default()
    };
    let l = lay(&book, &req);
    let colored: Vec<char> = l
        .glyphs
        .iter()
        .filter(|g| g.fill.is_some())
        .map(|g| g.ch)
        .collect();
    assert_eq!(colored, vec!['b', 'c', 'b', 'c']);
    assert!(l.glyphs[0].fill.is_none(), "'a' stays uncolored");
}

#[test]
fn t2w_changes_the_face_and_the_metrics() {
    let book = book();
    let t2w = [("bold", true)];
    let mut req = TextRequest::plain("bold thin");
    req.maps = StyleMaps {
        t2w: &t2w,
        ..StyleMaps::default()
    };
    let l = lay(&book, &req);
    assert!(l.glyphs[0].face.key.bold);
    assert!(!l.glyphs[4].face.key.bold);
}

#[test]
fn t2g_sweeps_a_gradient_across_the_occurrence() {
    let book = book();
    let stops = [
        Srgb::from_hex("#000000").unwrap(),
        Srgb::from_hex("#FFFFFF").unwrap(),
    ];
    let t2g: [(&str, &[Srgb]); 1] = [("abcd", &stops)];
    let mut req = TextRequest::plain("abcd");
    req.maps = StyleMaps {
        t2g: &t2g,
        ..StyleMaps::default()
    };
    let l = lay(&book, &req);
    let first = l.glyphs[0].fill.expect("gradient fill");
    let last = l.glyphs[3].fill.expect("gradient fill");
    assert!(first.r < 0.01, "first stop black");
    assert!(last.r > 0.99, "last stop white");
    let mid = l.glyphs[1].fill.expect("gradient fill");
    assert!(mid.r > 0.05 && mid.r < 0.95, "interior interpolates");
}

#[test]
fn source_ranges_compose_with_literal_styles_without_losing_markup_or_unicode() {
    let book = book();
    let source = "é<b>ABA</b>é";
    let last_a = source.rfind('A').unwrap();
    let last_range = [(last_a, last_a + 1)];
    let styles = [
        SourceStyle {
            bold: Some(false),
            ..SourceStyle::new(SourceSelector::Literal("A"))
        },
        SourceStyle {
            family: Some("IBM Plex Sans"),
            bold: Some(true),
            italic: Some(true),
            ..SourceStyle::new(SourceSelector::Ranges(&last_range))
        },
    ];
    let mut request = TextRequest::markup(source);
    request.maps.source_styles = &styles;
    let layout = lay(&book, &request);
    let glyphs = &layout.glyphs;
    assert_eq!(glyphs.len(), 5);
    assert_eq!(glyphs[0].span, (0, 2));
    assert!(!glyphs[1].face.key.bold);
    assert!(glyphs[2].face.key.bold);
    assert_eq!(glyphs[3].span, last_range[0]);
    assert_eq!(glyphs[3].face.family, "IBM Plex Sans");
    assert!(glyphs[3].face.key.bold && glyphs[3].face.key.italic);
    assert!(!glyphs[4].face.key.bold);
    assert_eq!(layout.select(last_range[0]), [3]);
}

#[test]
fn resolved_styles_preserve_the_existing_native_map_layout_and_paint() {
    let book = book();
    let stops = [Srgb::from_rgb8(255, 0, 0), Srgb::from_rgb8(0, 0, 255)];
    let families = [("B", "IBM Plex Sans")];
    let slants = [("B", true)];
    let weights = [("A", true)];
    let gradients: [(&str, &[Srgb]); 1] = [("AB", &stops)];
    let mut old_request = TextRequest::plain("éABA");
    old_request.maps = StyleMaps {
        t2f: &families,
        t2s: &slants,
        t2w: &weights,
        t2g: &gradients,
        ..StyleMaps::default()
    };
    let old = lay(&book, &old_request);

    let b = [(3, 4)];
    let a = [(2, 3), (4, 5)];
    let ab = [(2, 4)];
    let styles = [
        SourceStyle {
            family: Some("IBM Plex Sans"),
            italic: Some(true),
            ..SourceStyle::new(SourceSelector::Ranges(&b))
        },
        SourceStyle {
            bold: Some(true),
            ..SourceStyle::new(SourceSelector::Ranges(&a))
        },
        SourceStyle {
            gradient: &stops,
            ..SourceStyle::new(SourceSelector::Ranges(&ab))
        },
    ];
    let mut new_request = TextRequest::plain("éABA");
    new_request.maps.source_styles = &styles;
    let new = lay(&book, &new_request);
    assert_eq!(old, new);
}

#[test]
fn range_gradients_restart_per_occurrence_and_respect_whole_entities() {
    let book = book();
    let source = "<b>AB</b>&amp;<b>AB</b>";
    let first = source.find("AB").unwrap();
    let second = source.rfind("AB").unwrap();
    let entity = source.find("&amp;").unwrap();
    let ranges = [(first, first + 2), (second, second + 2)];
    let partial_entity = [(entity + 1, entity + 4)];
    let stops = [Srgb::from_rgb8(255, 0, 0), Srgb::from_rgb8(0, 0, 255)];
    let styles = [
        SourceStyle {
            gradient: &stops,
            ..SourceStyle::new(SourceSelector::Ranges(&ranges))
        },
        SourceStyle {
            color: Some(Srgb::from_rgb8(0, 255, 0)),
            family: Some("IBM Plex Sans"),
            ..SourceStyle::new(SourceSelector::Ranges(&partial_entity))
        },
    ];
    let mut request = TextRequest::markup(source);
    request.maps.source_styles = &styles;
    let layout = lay(&book, &request);
    let glyphs = &layout.glyphs;
    assert_eq!(glyphs.len(), 5);
    for (index, color) in [(0, stops[0]), (1, stops[1]), (3, stops[0]), (4, stops[1])] {
        assert_eq!(glyphs[index].fill, Some(color));
    }
    assert_eq!(glyphs[2].span, (entity, entity + 5));
    assert_eq!(glyphs[2].face.family, "Computer Modern");
    assert_eq!(glyphs[2].fill, None);
}

// ── Inherited and source-scoped configuration ───────────────────────────

#[test]
fn configured_markup_scopes_keep_utf8_entity_and_glyph_source_identity() {
    let book = book();
    let source = "é<b>AB</b>&amp;";
    let a = source.find('A').unwrap();
    let end = source.find("</b>").unwrap() + 4;
    let entity = source.find("&amp;").unwrap();
    let green = Srgb::from_rgb8(0, 255, 0);
    let red = Srgb::from_rgb8(255, 0, 0);
    let blue = Srgb::from_rgb8(0, 0, 255);
    let mut inherited = CharStyle::base();
    StyleFields {
        color: Some(green),
        family: Some("IBM Plex Sans"),
        italic: Some(true),
        ..StyleFields::default()
    }
    .apply_to(&mut inherited)
    .unwrap();
    let scopes = [
        // A narrower scope wins even when it is declared before its parent.
        ScopedStyle {
            range: (a, a + 1),
            fields: StyleFields {
                color: Some(blue),
                bold: Some(false),
                ..StyleFields::default()
            },
        },
        ScopedStyle {
            range: (2, end),
            fields: StyleFields {
                color: Some(red),
                bold: Some(false),
                ..StyleFields::default()
            },
        },
        // An entity's source span must be wholly covered to select it.
        ScopedStyle {
            range: (entity + 1, entity + 4),
            fields: StyleFields {
                bold: Some(true),
                color: Some(blue),
                ..StyleFields::default()
            },
        },
    ];
    let mut request = TextRequest::markup(source);
    request.maps.scoped_styles = &scopes;
    let layout = layout_text_with_style(&book, &request, &inherited).unwrap();
    assert_eq!(
        layout
            .glyphs
            .iter()
            .map(|glyph| glyph.ch)
            .collect::<String>(),
        "éAB&"
    );
    assert_eq!(
        layout
            .glyphs
            .iter()
            .map(|glyph| glyph.span)
            .collect::<Vec<_>>(),
        [(0, 2), (a, a + 1), (a + 1, a + 2), (entity, entity + 5)]
    );
    assert_eq!(layout.select((a, a + 1)), [1]);
    assert!(layout.glyphs.iter().all(|glyph| glyph.face.key.italic));
    assert!(
        layout
            .glyphs
            .iter()
            .all(|glyph| glyph.face.family == "IBM Plex Sans")
    );
    assert!(
        !layout.glyphs[1].face.key.bold,
        "content scope overrides <b>"
    );
    assert!(
        layout.glyphs[2].face.key.bold,
        "<b> overrides element scope"
    );
    assert!(
        !layout.glyphs[3].face.key.bold,
        "partial entity is untouched"
    );
    assert_eq!(
        layout
            .glyphs
            .iter()
            .map(|glyph| glyph.fill)
            .collect::<Vec<_>>(),
        [Some(green), Some(blue), Some(red), Some(green)]
    );
}

#[test]
fn nested_scopes_precede_equal_range_declaration_order() {
    let book = book();
    let red = Srgb::from_rgb8(255, 0, 0);
    let blue = Srgb::from_rgb8(0, 0, 255);
    let green = Srgb::from_rgb8(0, 255, 0);
    let scopes = [
        ScopedStyle {
            range: (2, 4),
            fields: StyleFields {
                color: Some(blue),
                bold: Some(false),
                ..StyleFields::default()
            },
        },
        ScopedStyle {
            range: (0, 6),
            fields: StyleFields {
                color: Some(red),
                bold: Some(true),
                ..StyleFields::default()
            },
        },
        ScopedStyle {
            range: (2, 4),
            fields: StyleFields {
                color: Some(green),
                italic: Some(true),
                ..StyleFields::default()
            },
        },
    ];
    let mut request = TextRequest::plain("abcdef");
    request.maps.scoped_styles = &scopes;
    let layout = lay(&book, &request);
    for (index, glyph) in layout.glyphs.iter().enumerate() {
        let inner = (2..4).contains(&index);
        assert_eq!(glyph.face.key.bold, !inner);
        assert_eq!(glyph.face.key.italic, inner);
        assert_eq!(glyph.fill, Some(if inner { green } else { red }));
    }
}

#[test]
fn crossing_scopes_compose_only_supplied_fields_in_authored_order() {
    let red = Srgb::from_rgb8(255, 0, 0);
    let blue = Srgb::from_rgb8(0, 0, 255);
    let scopes = [
        ScopedStyle {
            range: (0, 4),
            fields: StyleFields {
                color: Some(red),
                bold: Some(true),
                ..StyleFields::default()
            },
        },
        ScopedStyle {
            range: (2, 6),
            fields: StyleFields {
                color: Some(blue),
                italic: Some(true),
                ..StyleFields::default()
            },
        },
    ];
    let forward = plain_chars_with_scoped_styles("abcdef", &CharStyle::base(), &scopes).unwrap();
    let reversed = [scopes[1].clone(), scopes[0].clone()];
    let backward = plain_chars_with_scoped_styles("abcdef", &CharStyle::base(), &reversed).unwrap();
    for (index, (first, second)) in forward.iter().zip(&backward).enumerate() {
        assert_eq!(first.style.bold, index < 4);
        assert_eq!(first.style.italic, index >= 2);
        assert_eq!(second.style.bold, first.style.bold);
        assert_eq!(second.style.italic, first.style.italic);
        assert_eq!(first.style.color, Some(if index < 2 { red } else { blue }));
        assert_eq!(second.style.color, Some(if index < 4 { red } else { blue }));
        assert_eq!(first.span, (index, index + 1));
    }
}

#[test]
fn absolute_and_relative_sizes_compose_with_inherited_and_inline_sizes() {
    let book = book();
    let mut inherited = CharStyle::base();
    StyleFields {
        size: Some(SizeChange::Absolute(1.5)),
        ..StyleFields::default()
    }
    .apply_to(&mut inherited)
    .unwrap();
    let scopes = [
        ScopedStyle {
            range: (2, 3),
            fields: StyleFields {
                size: Some(SizeChange::Relative(0.5)),
                ..StyleFields::default()
            },
        },
        ScopedStyle {
            range: (1, 3),
            fields: StyleFields {
                size: Some(SizeChange::Absolute(0.75)),
                ..StyleFields::default()
            },
        },
        ScopedStyle {
            range: (0, 4),
            fields: StyleFields {
                size: Some(SizeChange::Relative(2.0)),
                ..StyleFields::default()
            },
        },
    ];
    let mut request = TextRequest::plain("abcd");
    request.maps.scoped_styles = &scopes;
    let layout = layout_text_with_style(&book, &request, &inherited).unwrap();
    for (glyph, expected) in layout.glyphs.iter().zip([3.0, 0.75, 0.375, 3.0]) {
        assert!((glyph.size - expected).abs() < EPS);
    }

    let source = "<big>A<small>B</small>C</big>D";
    let b = source.find('B').unwrap();
    let end = source.find("</big>").unwrap() + 6;
    let scopes = [
        ScopedStyle {
            range: (b, b + 1),
            fields: StyleFields {
                size: Some(SizeChange::Relative(3.0)),
                ..StyleFields::default()
            },
        },
        ScopedStyle {
            range: (0, end),
            fields: StyleFields {
                size: Some(SizeChange::Absolute(2.0)),
                ..StyleFields::default()
            },
        },
    ];
    let mut request = TextRequest::markup(source);
    request.maps.scoped_styles = &scopes;
    let layout = layout_text_with_style(&book, &request, &inherited).unwrap();
    for (glyph, expected) in layout.glyphs.iter().zip([2.4, 6.0, 2.4, 1.5]) {
        assert!((glyph.size - expected).abs() < EPS);
    }
}

#[test]
fn enclosing_absolute_size_is_resolved_before_inline_relative_size() {
    let source = "<big>A</big>";
    let base = CharStyle {
        size_factor: f64::MAX,
        ..CharStyle::base()
    };
    let scopes = [ScopedStyle {
        range: (0, source.len()),
        fields: StyleFields {
            size: Some(SizeChange::Absolute(1.0)),
            ..StyleFields::default()
        },
    }];
    let chars = parse_markup_with_scoped_styles(source, &base, &scopes).unwrap();
    assert_eq!(chars.len(), 1);
    assert!((chars[0].style.size_factor - 1.2).abs() < EPS);
    assert_eq!(chars[0].span, (5, 6));
}

#[test]
fn scoped_sizes_scale_real_glyph_paths_and_both_decorations() {
    let book = book();
    let blue = Srgb::from_rgb8(0, 0, 255);
    let scopes = [ScopedStyle {
        range: (1, 2),
        fields: StyleFields {
            color: Some(blue),
            size: Some(SizeChange::Absolute(2.0)),
            underline: Some(true),
            strike: Some(true),
            ..StyleFields::default()
        },
    }];
    let mut request = TextRequest::plain("AA");
    request.maps.scoped_styles = &scopes;
    let layout = lay(&book, &request);
    let first = &layout.glyphs[0];
    let second = &layout.glyphs[1];
    let first_path = glyph_quadpath(&book, first).unwrap();
    let second_path = glyph_quadpath(&book, second).unwrap();
    assert_eq!(first_path.num_points(), second_path.num_points());
    assert!(first_path.has_points());
    for (a, b) in first_path.points().iter().zip(second_path.points()) {
        assert!((b[0] - second.x - 2.0 * (a[0] - first.x)).abs() < EPS);
        assert!((b[1] - second.y - 2.0 * (a[1] - first.y)).abs() < EPS);
    }
    assert_eq!(layout.decorations.len(), 2);
    assert!(layout.decorations.iter().any(|line| line.y < second.y));
    assert!(layout.decorations.iter().any(|line| line.y > second.y));
    let reference = lay(&book, &TextRequest::markup("<u><s>A</s></u>"));
    assert_eq!(reference.decorations.len(), 2);
    for (line, unscaled) in layout.decorations.iter().zip(&reference.decorations) {
        assert_eq!(line.span, (1, 2));
        assert_eq!(line.fill, Some(blue));
        assert!((line.x - second.x).abs() < EPS);
        assert!((line.width - 2.0 * unscaled.width).abs() < EPS);
        assert!((line.height - 2.0 * unscaled.height).abs() < EPS);
        assert!((line.y - second.y - 2.0 * unscaled.y).abs() < EPS);
    }
}

#[test]
fn decorations_split_at_configured_color_size_and_script_boundaries() {
    let book = book();
    let red = Srgb::from_rgb8(255, 0, 0);
    let blue = Srgb::from_rgb8(0, 0, 255);
    let scopes = [
        ScopedStyle {
            range: (0, 3),
            fields: StyleFields {
                color: Some(red),
                underline: Some(true),
                strike: Some(true),
                ..StyleFields::default()
            },
        },
        ScopedStyle {
            range: (1, 2),
            fields: StyleFields {
                color: Some(blue),
                size: Some(SizeChange::Absolute(2.0)),
                ..StyleFields::default()
            },
        },
    ];
    let mut request = TextRequest::plain("AAA");
    request.maps.scoped_styles = &scopes;
    let layout = lay(&book, &request);
    assert_eq!(layout.decorations.len(), 6);
    for index in 0..3 {
        let lines: Vec<_> = layout
            .decorations
            .iter()
            .filter(|line| line.span == (index, index + 1))
            .collect();
        assert_eq!(lines.len(), 2);
        assert!(
            lines
                .iter()
                .all(|line| line.fill == Some(if index == 1 { blue } else { red }))
        );
    }
    let script = lay(&book, &TextRequest::markup("<u>A<sup>A</sup>A</u>"));
    assert_eq!(script.decorations.len(), 3);
    let raised = &script.glyphs[1];
    let raised_line = script
        .decorations
        .iter()
        .find(|line| line.span == raised.span)
        .unwrap();
    let baseline_line = &script.decorations[0];
    assert!((raised_line.y - raised.y - baseline_line.y * raised.size).abs() < EPS);
    assert!((raised_line.height - baseline_line.height * raised.size).abs() < EPS);
}

#[test]
fn local_false_flags_can_remove_inherited_and_inline_decorations() {
    let book = book();
    let source = "<u><s>AB</s></u>C";
    let a = source.find('A').unwrap();
    let scopes = [ScopedStyle {
        range: (a, a + 1),
        fields: StyleFields {
            underline: Some(false),
            strike: Some(false),
            ..StyleFields::default()
        },
    }];
    let mut request = TextRequest::markup(source);
    request.maps.scoped_styles = &scopes;
    let layout = lay(&book, &request);
    assert_eq!(layout.decorations.len(), 2);
    assert!(
        layout
            .decorations
            .iter()
            .all(|line| line.span == (a + 1, a + 2))
    );
}

#[test]
fn existing_literal_and_source_maps_still_override_configured_scopes() {
    let book = book();
    let red = Srgb::from_rgb8(255, 0, 0);
    let blue = Srgb::from_rgb8(0, 0, 255);
    let scopes = [ScopedStyle {
        range: (0, 9),
        fields: StyleFields {
            color: Some(blue),
            bold: Some(false),
            ..StyleFields::default()
        },
    }];
    let weights = [("A", true)];
    let colors = [("AB", red)];
    let styles = [SourceStyle {
        bold: Some(false),
        family: Some("IBM Plex Sans"),
        ..SourceStyle::new(SourceSelector::Literal("B"))
    }];
    let mut request = TextRequest::markup("<b>AB</b>");
    request.maps = StyleMaps {
        scoped_styles: &scopes,
        t2c: &colors,
        t2w: &weights,
        source_styles: &styles,
        ..StyleMaps::default()
    };
    let layout = lay(&book, &request);
    assert!(layout.glyphs[0].face.key.bold);
    assert!(!layout.glyphs[1].face.key.bold);
    assert_eq!(layout.glyphs[1].face.family, "IBM Plex Sans");
    assert!(layout.glyphs.iter().all(|glyph| glyph.fill == Some(red)));
}

#[test]
fn malformed_scopes_and_invalid_sizes_return_named_errors_without_mutation() {
    let source = "éA";
    for range in [(1, 2), (0, 1), (2, 1), (0, 4), (0, usize::MAX)] {
        let scopes = [ScopedStyle {
            range,
            fields: StyleFields::default(),
        }];
        let error =
            plain_chars_with_scoped_styles(source, &CharStyle::base(), &scopes).unwrap_err();
        assert!(matches!(error, TextError::Style { .. }));
        assert!(error.to_string().contains("UTF-8 source byte range"));
    }
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -1.0] {
        let invalid_base = CharStyle {
            size_factor: value,
            ..CharStyle::base()
        };
        assert!(plain_chars_with_scoped_styles("A", &invalid_base, &[]).is_err());
        assert!(parse_markup_with_scoped_styles("<b>A</b>", &invalid_base, &[]).is_err());
        for size in [SizeChange::Absolute(value), SizeChange::Relative(value)] {
            let fields = StyleFields {
                bold: Some(true),
                size: Some(size),
                ..StyleFields::default()
            };
            let mut base = CharStyle::base();
            let error = fields.apply_to(&mut base).unwrap_err();
            assert!(matches!(error, TextError::Style { .. }));
            assert_eq!(base, CharStyle::base(), "validation must precede mutation");
        }
    }
    for (inherited, factor) in [(f64::MAX, 2.0), (f64::MIN_POSITIVE, f64::MIN_POSITIVE)] {
        let mut base = CharStyle {
            size_factor: inherited,
            ..CharStyle::base()
        };
        let before = base.clone();
        let fields = StyleFields {
            color: Some(Srgb::from_rgb8(255, 0, 0)),
            size: Some(SizeChange::Relative(factor)),
            ..StyleFields::default()
        };
        assert!(fields.apply_to(&mut base).is_err());
        assert_eq!(base, before);
    }
}

#[test]
fn scoped_style_resource_budgets_cover_layers_markup_and_range_work() {
    use fmn_text::maps::{MAX_SCOPED_STYLE_LAYERS, MAX_SCOPED_STYLE_WORK};

    let empty = ScopedStyle {
        range: (0, 0),
        fields: StyleFields::default(),
    };
    let too_many = vec![empty; MAX_SCOPED_STYLE_LAYERS + 1];
    let error = plain_chars_with_scoped_styles("", &CharStyle::base(), &too_many).unwrap_err();
    assert!(error.to_string().contains("4096-layer limit"));

    let source = "<b>A</b>".repeat(MAX_SCOPED_STYLE_LAYERS);
    let scopes = [ScopedStyle {
        range: (0, source.len()),
        fields: StyleFields::default(),
    }];
    let error = parse_markup_with_scoped_styles(&source, &CharStyle::base(), &scopes).unwrap_err();
    assert!(error.to_string().contains("4096-layer limit"));

    let source = "a".repeat(MAX_SCOPED_STYLE_WORK / 64 + 1);
    let scopes = vec![
        ScopedStyle {
            range: (0, source.len()),
            fields: StyleFields::default(),
        };
        64
    ];
    let error = plain_chars_with_scoped_styles(&source, &CharStyle::base(), &scopes).unwrap_err();
    assert!(error.to_string().contains("16777216-byte-work limit"));

    let too_long = "F".repeat(fmn_text::markup::MAX_ATTR_LEN + 1);
    assert!(
        StyleFields {
            family: Some(&too_long),
            ..StyleFields::default()
        }
        .validate()
        .is_err()
    );
    for red in [f64::NAN, -0.1, 1.1] {
        assert!(
            StyleFields {
                color: Some(Srgb {
                    r: red,
                    g: 0.0,
                    b: 0.0
                }),
                ..StyleFields::default()
            }
            .validate()
            .is_err()
        );
    }
}

// ── Submobject indexing (the Reference's conventions) ───────────────────

#[test]
fn submobjects_are_nonspace_glyphs_in_order() {
    let book = book();
    let l = plain(&book, "ab cd");
    assert_eq!(l.submobject_count(), 4, "spaces produce no submobject");
    let chars: Vec<char> = l.glyphs.iter().map(|g| g.ch).collect();
    assert_eq!(chars, vec!['a', 'b', 'c', 'd']);
    for (i, g) in l.glyphs.iter().enumerate() {
        assert_eq!(g.submobject_index, i);
    }
    let slice: Vec<char> = l.submobject_slice(1, 3).iter().map(|g| g.ch).collect();
    assert_eq!(slice, vec!['b', 'c'], "Text[1:3]");
}

#[test]
fn isolate_style_selection_by_source_bytes() {
    let book = book();
    let src = "ab cd";
    let l = plain(&book, src);
    let cd = l.select((3, 5));
    assert_eq!(cd.len(), 2);
    assert_eq!(l.glyphs[cd[0]].ch, 'c');
}

// ── Output geometry ─────────────────────────────────────────────────────

#[test]
fn glyph_outlines_are_positioned_quadpaths() {
    let book = book();
    let l = plain(&book, "oo");
    let p0 = glyph_quadpath(&book, &l.glyphs[0]).unwrap();
    let p1 = glyph_quadpath(&book, &l.glyphs[1]).unwrap();
    assert!(p0.has_points() && p1.has_points());
    assert!(p0.num_points() > 8, "an 'o' has two contours of curves");
    // The second 'o' is the same outline translated by the advance.
    let dx = l.glyphs[1].x - l.glyphs[0].x;
    assert!(dx > 0.1);
    for (a, b) in p0.points().iter().zip(p1.points().iter()) {
        assert!((a[0] + dx - b[0]).abs() < 1e-9);
        assert!((a[1] - b[1]).abs() < 1e-9);
    }
}

// ── Chaos (markup is untrusted-adjacent) ────────────────────────────────

#[test]
fn random_markup_never_panics() {
    let book = book();
    let mut state = 0x00DD_F00D_u64;
    let pool = [
        "<",
        ">",
        "</",
        "b",
        "i",
        "span",
        "sub",
        "sup",
        "&",
        ";",
        "amp",
        "#",
        "\"",
        "=",
        " ",
        "foreground",
        "x",
        "\n",
        "big",
        "<b>",
        "</b>",
        "<span ",
        "'",
        "🦀",
        "&#x41;",
    ];
    for _ in 0..4_000 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let len = (state >> 40) as usize % 20;
        let mut s = String::new();
        let mut local = state;
        for _ in 0..len {
            local = local
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            s.push_str(pool[(local >> 33) as usize % pool.len()]);
        }
        // Must return a Result — never panic, never hang.
        let _ = layout_text(&book, &TextRequest::markup(&s));
        let _ = layout_text(&book, &TextRequest::plain(&s));
    }
}

#[test]
fn nonbreaking_spaces_hold_measurements_together_without_extra_glyphs() {
    let book = book();
    for glue in ['\u{00a0}', '\u{2007}', '\u{202f}'] {
        let value = format!("12{glue}kg");
        let text = format!("a {value} z");
        for breaker in [LineBreaker::Greedy, LineBreaker::LeastBadness] {
            let mut request = TextRequest::plain(&text);
            request.breaker = breaker;
            // Even an overlong number-and-unit pair is indivisible.
            request.width = Some(plain(&book, "12").width + 0.01);
            let result = lay(&book, &request);
            assert_eq!(result.lines.len(), 3, "{breaker:?}, {glue:?}");
            assert_eq!(result.lines[1].glyphs, (1, 5));
            assert_eq!(&text[result.glyphs[3].span.0..result.glyphs[3].span.1], "k");
            assert_eq!(result.glyphs[3].char_index, 5);
            assert!((result.lines[1].width - plain(&book, &value).width).abs() < EPS);
        }
        let prefix = format!("a {value}");
        let text = format!("{prefix} lengthy");
        let mut request = TextRequest::plain(&text);
        request.width = Some(plain(&book, &prefix).width + 0.3);
        request.justify = true;
        let result = lay(&book, &request);
        let natural = plain(&book, &prefix);
        assert!((result.lines[0].width - request.width.unwrap()).abs() < EPS);
        // All extra slack belongs to the ordinary space following 'a'.
        assert!((result.glyphs[1].x - natural.glyphs[1].x - 0.3).abs() < EPS);
        assert!((result.glyphs[3].x - natural.glyphs[3].x - 0.3).abs() < EPS);
    }
}

#[test]
fn escaped_markup_spaces_use_the_decoded_line_break_class() {
    use fmn_text::shape::{ShapedItem, shape};

    let book = book();
    let markup = "a 12&#x202F;<b>kg</b> z";
    let mut request = TextRequest::markup(markup);
    request.width = Some(plain(&book, "12").width + 0.01);
    let result = lay(&book, &request);
    assert_eq!(result.lines.len(), 3);
    assert_eq!(result.lines[1].glyphs, (1, 5));
    let chars = parse_markup_with_scoped_styles(markup, &CharStyle::base(), &[]).unwrap();
    let items = shape(&book, &chars, false).unwrap();
    // Public shaping still exposes a space as its advance and source span.
    assert!(items.iter().any(|item| matches!(
        item, ShapedItem::Space { width, span }
            if *width > 0.0 && &markup[span.0..span.1] == "&#x202F;"
    )));
}

#[test]
fn tabs_align_columns_and_recompute_stops_after_wrap() {
    let book = book();
    let stop = plain(&book, " ").lines[0].width * 8.0;
    let text = "\tA\tB\n  A\tB";
    let full = plain(&book, text);
    assert!((full.glyphs[0].x - stop).abs() < EPS);
    assert!((full.glyphs[1].x - 2.0 * stop).abs() < EPS);
    assert!((full.glyphs[3].x - stop).abs() < EPS);
    for breaker in [LineBreaker::Greedy, LineBreaker::LeastBadness] {
        let mut req = TextRequest::plain(text);
        req.breaker = breaker;
        req.width = Some(stop + plain(&book, "B").width + 0.01);
        let wrapped = lay(&book, &req);
        assert_eq!(wrapped.lines.len(), 3, "{breaker:?}");
        assert_eq!(wrapped.glyphs[1].line, 1);
        assert!(wrapped.glyphs[1].x.abs() < EPS);
        assert!((wrapped.glyphs[0].x - stop).abs() < EPS);
        assert!((wrapped.glyphs[2].x - stop / 4.0).abs() < EPS);
        assert!((wrapped.glyphs[3].x - stop).abs() < EPS);
        assert_eq!(wrapped.select((0, 4)), vec![0, 1]);
    }
}

#[test]
fn hard_breaks_keep_original_source_spans_and_empty_lines() {
    let book = book();
    for ending in ["\r\n", "\r", "\n", "\u{000b}", "\u{000c}", "\u{0085}", "\u{2028}", "\u{2029}"] {
        let text = format!("α{ending}{ending}b");
        let result = plain(&book, &text);
        assert_eq!(result.lines.len(), 3, "{ending:?}");
        assert_eq!(result.lines[1].glyphs, (1, 1));
        assert_eq!(result.glyphs[1].line, 2);
        assert_eq!(result.glyphs[1].span, (text.len() - 1, text.len()));
        assert_eq!(result.glyphs[1].char_index, text.chars().count() - 1);
    }
    let source = "a&#13;&#10;<b>b</b>&#9;c";
    let markup = lay(&book, &TextRequest::markup(source));
    assert_eq!(markup.lines.len(), 2);
    assert_eq!(markup.glyphs[2].line, 1);
    assert_eq!(markup.glyphs[2].span, (source.len() - 1, source.len()));
    assert!((markup.glyphs[2].x - 8.0 * plain(&book, " ").lines[0].width).abs() < EPS);
}

#[test]
fn explicit_break_spacing_preserves_wraps_spans_and_empty_lines() {
    use fmn_text::layout::layout_text_with_break_spacing;
    use fmn_text::markup::CharStyle;

    let book = book();
    let mut req = TextRequest::plain("aa aa\r\n\r\nbb");
    req.width = Some(plain(&book, "aa").width + 0.01);
    let original = lay(&book, &req);
    let layout =
        |spacing: &[f64]| layout_text_with_break_spacing(&book, &req, &CharStyle::base(), spacing);
    let adjusted = layout(&[0.75, -0.25]).unwrap();
    assert_eq!(original.lines.len(), 4); // soft wrap, hard break, empty line
    assert_eq!(adjusted.lines.len(), original.lines.len());
    for ((line, before), dy) in adjusted
        .lines
        .iter()
        .zip(&original.lines)
        .zip([0., 0., -0.75, -0.5])
    {
        assert_eq!(line.glyphs, before.glyphs);
        assert!((line.baseline - before.baseline - dy).abs() < EPS);
    }
    assert_eq!(adjusted.glyphs.len(), original.glyphs.len());
    for (glyph, old) in adjusted.glyphs.iter().zip(&original.glyphs) {
        assert_eq!(
            (glyph.line, glyph.span, glyph.x),
            (old.line, old.span, old.x)
        );
        let dy = if old.line == 3 { -0.5 } else { 0. };
        assert!((glyph.y - old.y - dy).abs() < EPS);
    }
    assert!(layout(&[0.5]).is_err());
    assert!(layout(&[0.0, f64::NAN]).is_err());
    assert_eq!(layout(&[0., 0.]).unwrap(), original);
}

#[test]
fn signed_break_spacing_updates_extents_and_refuses_accumulated_overflow() {
    use fmn_text::layout::layout_text_with_break_spacing;
    use fmn_text::markup::CharStyle;

    let book = book();
    let base = plain(&book, "x");
    let req = TextRequest::plain("x\nx");
    let raised = layout_text_with_break_spacing(&book, &req, &CharStyle::base(), &[-2.0]).unwrap();
    assert!((raised.lines[1].baseline - 0.8).abs() < EPS);
    assert!((raised.height - base.height - 0.8).abs() < EPS);
    assert_eq!(raised.depth, base.depth);
    let req = TextRequest::plain("x\n\nx");
    for spacing in [
        [f64::MAX, f64::MAX],
        [-f64::MAX, -f64::MAX],
        [0.0, f64::INFINITY],
    ] {
        assert!(layout_text_with_break_spacing(&book, &req, &CharStyle::base(), &spacing).is_err());
    }
    let mut req = TextRequest::plain("xx xx\nx");
    req.width = Some(base.width * 2.0 + 0.01);
    req.line_spacing = f64::MAX;
    assert!(layout_text_with_break_spacing(&book, &req, &CharStyle::base(), &[0.0]).is_err());
}

#[test]
fn explicit_break_spacing_preserves_styled_glyphs_decorations_and_unicode_spans() {
    use fmn_text::layout::layout_text_with_break_spacing;

    let book = book();
    let mut base = CharStyle::base();
    base.size_factor = 1.75;
    let mut req = TextRequest::markup("<u>éx</u>\u{2028}<big><s>x</s></big>\r\n<sub>x</sub>");
    req.line_spacing = 1.4;
    let original = layout_text_with_style(&book, &req, &base).unwrap();
    let adjusted = layout_text_with_break_spacing(&book, &req, &base, &[0.25, -0.1]).unwrap();
    assert_eq!(adjusted.lines.len(), 3);
    assert_eq!(adjusted.glyphs.len(), original.glyphs.len());
    assert_eq!(adjusted.decorations.len(), 2);
    for (glyph, before) in adjusted.glyphs.iter().zip(&original.glyphs) {
        let dy = [0.0, -0.25, -0.15][glyph.line];
        assert!((glyph.y - before.y - dy).abs() < EPS);
        let mut expected = before.clone();
        expected.y = glyph.y;
        assert_eq!(*glyph, expected);
    }
    for ((decoration, before), dy) in adjusted
        .decorations
        .iter()
        .zip(&original.decorations)
        .zip([0.0, -0.25])
    {
        assert!((decoration.y - before.y - dy).abs() < EPS);
        let mut expected = before.clone();
        expected.y = decoration.y;
        assert_eq!(*decoration, expected);
    }
    assert!((adjusted.lines[1].baseline - (-1.4 * 1.2 - 0.25)).abs() < EPS);
    assert!((adjusted.lines[2].baseline - (-2.8 * 1.2 - 0.15)).abs() < EPS);
}

#[test]
fn tabbed_justification_keeps_anchored_columns() {
    let book = book();
    let prefix = "  a b\t c d";
    let natural = plain(&book, prefix);
    let text = format!("{prefix} longword");
    let mut req = TextRequest::plain(&text);
    req.width = Some(natural.width + 0.1);
    req.justify = true;
    let result = lay(&book, &req);
    assert_eq!(result.lines.len(), 2);
    assert!((result.glyphs[0].x - natural.glyphs[0].x).abs() < EPS);
    assert!((result.glyphs[1].x - natural.glyphs[1].x).abs() < EPS);
    assert!((result.glyphs[2].x - natural.glyphs[2].x).abs() < EPS);
    assert!((result.glyphs[3].x - natural.glyphs[3].x - 0.1).abs() < EPS);
}

#[test]
fn discretionary_breaks_keep_original_spans_and_only_ink_at_selected_hyphens() {
    let book = book();
    for (marker, hyphen) in [('\u{ad}', true), ('\u{200b}', false)] {
        let source = format!("re{marker}mark");
        let span = (2, 2 + marker.len_utf8());
        let ordinary = plain(&book, "remark");
        let unwrapped = plain(&book, &source);
        assert_eq!(unwrapped.width, ordinary.width);
        assert!(unwrapped.select(span).is_empty());
        let width = plain(&book, "re-").width + 0.01;
        for breaker in [LineBreaker::Greedy, LineBreaker::LeastBadness] {
            let mut req = TextRequest::plain(&source);
            req.width = Some(width);
            req.breaker = breaker;
            let wrapped = lay(&book, &req);
            assert_eq!(wrapped.lines.len(), 2);
            let (start, end) = wrapped.lines[0].glyphs;
            let line: String = wrapped.glyphs[start..end].iter().map(|g| g.ch).collect();
            assert_eq!(line, if hyphen { "re-" } else { "re" });
            assert_eq!(wrapped.glyphs[end].span, (span.1, span.1 + 1));
            assert_eq!(wrapped.select(span), if hyphen { vec![2] } else { vec![] });
            assert!((wrapped.lines[0].width - plain(&book, &line).width).abs() < EPS);
            req.width = Some(100.0);
            let wide = lay(&book, &req);
            assert_eq!(wide.lines.len(), 1);
            assert_eq!(wide.glyphs.len(), ordinary.glyphs.len());
            assert!((wide.width - ordinary.width).abs() < EPS);
        }
    }
}

#[test]
fn conditional_hyphen_width_changes_the_chosen_break_and_stays_out_of_justification() {
    let book = book();
    let source = "a ab\u{ad}cdef";
    let width = (plain(&book, "a ab").width + plain(&book, "a ab-").width) / 2.0;
    for breaker in [LineBreaker::Greedy, LineBreaker::LeastBadness] {
        let mut req = TextRequest::plain(source);
        req.width = Some(width);
        req.breaker = breaker;
        req.justify = true;
        let layout = lay(&book, &req);
        let text: Vec<String> = layout
            .lines
            .iter()
            .map(|line| {
                layout.glyphs[line.glyphs.0..line.glyphs.1]
                    .iter()
                    .map(|g| g.ch)
                    .collect()
            })
            .collect();
        assert_eq!(text, ["a", "ab-", "cdef"]);
        assert!((layout.lines[1].width - plain(&book, "ab-").width).abs() < EPS);
    }
}

#[test]
fn invisible_breaks_preserve_ligatures_and_rich_marker_style() {
    let book = book();
    let mut req = TextRequest::plain("office");
    req.ligatures = true;
    let unmarked = lay(&book, &req);
    for width in [None, Some(100.0)] {
        let mut marked = TextRequest::plain("of\u{ad}fice");
        marked.ligatures = true;
        marked.width = width;
        let actual = lay(&book, &marked);
        assert_eq!(actual.width, unmarked.width);
        assert_eq!(
            actual.glyphs.iter().map(|g| g.gid).collect::<Vec<_>>(),
            unmarked.glyphs.iter().map(|g| g.gid).collect::<Vec<_>>()
        );
    }
    let source = "re<span foreground=\"#ff0000\">&#173;</span>mark";
    let start = source.find("&#173;").unwrap();
    let mut markup = TextRequest::markup(source);
    markup.width = Some(plain(&book, "re-").width + 0.01);
    markup.ligatures = true;
    let result = lay(&book, &markup);
    let selected = result.select((start, start + "&#173;".len()));
    assert_eq!(selected, [2]);
    assert_eq!(result.glyphs[2].fill, Some(Srgb::from_rgb8(255, 0, 0)));
    assert_eq!(result.glyphs[2].ch, '-');
    let literal = plain(&book, "re-");
    assert_eq!(
        glyph_quadpath(&book, &result.glyphs[2]).unwrap().points(),
        glyph_quadpath(&book, &literal.glyphs[2]).unwrap().points()
    );
}
