//! The fm-7dw acceptance suite: Tex→submobject structural fixtures, the
//! span-map consumption surface, cache round-trip and key sensitivity
//! (pack/engine changes miss correctly; hits are bit-identical), the
//! parallel preflight's cache-warming contract, and the named error
//! surface at construction time.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use fmn_cache::{NamespacePolicy, Store, StoreConfig};
use fmn_platform::clock::FakeClock;
use fmn_platform::fs::VirtualFs;
use fmn_tex::{MacroSet, Mode, Style, TexEngine, Typeset, TypesetError};
use std::sync::Arc;

const MAGIC_V3: &[u8; 8] = b"FMNTEX\x00\x03";

fn engine() -> TexEngine {
    TexEngine::new("fmd-math/pack/default", None).expect("engine")
}

// Host path semantics validate the root even over a VirtualFs.
const VIRTUAL_CACHE_ROOT: &str = if cfg!(windows) { r"C:\cache" } else { "/cache" };

fn store() -> Store {
    Store::open(
        Arc::new(VirtualFs::new()),
        Arc::new(FakeClock::new()),
        VIRTUAL_CACHE_ROOT,
        StoreConfig::default(),
    )
    .expect("store")
}

// ---------------------------------------------------------------------------
// Structural fixtures: family shapes for corpus-shaped strings
// ---------------------------------------------------------------------------

#[test]
fn submobject_counts_are_locked_for_corpus_shapes() {
    let e = engine();
    // (source, glyphs, rules, drawn paths) — the family shape a consumer
    // builds VMobjects from. Locked: a drift is a layout change to
    // adjudicate.
    for (src, glyphs, rules, paths) in [
        ("=", 1, 0, 0),
        (r"e^{i\pi} + 1 = 0", 7, 0, 0),
        (r"\frac{d}{dx}", 3, 1, 0), // the fraction bar is a rule
        (r"\sqrt{x}", 2, 1, 0),     // surd glyph + overbar rule
        (r"\int_0^\infty e^{-x^2}\,dx", 9, 0, 0),
        // TeX sizes the matrix parens from cmex (ADR-0028): two glyphs.
        (r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}", 6, 0, 0),
        // Three glyphs, then LaTeX's \upbracefill: four cmex pieces and two
        // fill rules (franken_markdown 2f1e00c).
        (r"\overbrace{x+y}", 7, 2, 0),
    ] {
        let t = e.typeset(Mode::Math(Style::Display), src).unwrap();
        assert_eq!(
            (
                t.layout.glyphs.len(),
                t.layout.rules.len(),
                t.layout.paths.len()
            ),
            (glyphs, rules, paths),
            "family shape drifted for {src:?}"
        );
        assert_eq!(
            t.subs.len(),
            glyphs + rules + paths,
            "submobject table covers every primitive for {src:?}"
        );
    }
}

/// fm-tex-constructs-t2-1wfq: the common constructs outside the 3b1b corpus
/// build their families, and each one's source selects its own ink.
#[test]
fn constructs_outside_the_corpus_lock_their_shapes_and_spans() {
    let e = engine();
    let math = Mode::Math(Style::Display);
    // (mode, source, glyphs, rules, paths, needle, primitives it selects)
    for (mode, src, glyphs, rules, paths, needle, selected) in [
        // The slash and the relation: `\not` selects only the slash.
        (math, r"a \not= b", 4, 0, 0, r"\not", 1),
        (math, r"\lvert x \rvert", 3, 0, 0, "x", 1),
        (math, r"a\hspace{1cm}b", 2, 0, 0, "b", 1),
        // Four frame rules around the body; the whole construct selects all five.
        (math, r"\boxed{x}", 1, 4, 0, r"\boxed{x}", 5),
        (math, r"\cfrac{1}{x}", 2, 1, 0, "x", 1),
        (math, r"\genfrac{(}{)}{0pt}{}{n}{k}", 4, 0, 0, "k", 1),
        (math, r"\textit{word}", 4, 0, 0, r"\textit{word}", 4),
        (math, r"a \leqslant b", 3, 0, 0, r"\leqslant", 1),
        (math, r"\therefore\ \square", 2, 0, 0, r"\square", 1),
        (math, r"\mathscr{L}", 1, 0, 0, r"\mathscr{L}", 1),
        (
            math,
            r"\begin{gather*} a \\ b \end{gather*}",
            2,
            0,
            0,
            "b",
            1,
        ),
        (Mode::Text, r"\texttt{code} x", 5, 0, 0, r"\texttt{code}", 4),
        (math, r"\mathfrak{su}(2)", 5, 0, 0, r"\mathfrak{su}", 2),
        // One drawn stroke over the body; the whole construct selects both.
        (math, r"\cancel{x+y}", 3, 0, 1, r"\cancel{x+y}", 4),
        (math, r"\bcancel{x}^2", 2, 0, 1, "2", 1),
        (math, r"\xcancel{a}", 1, 0, 1, r"\xcancel{a}", 2),
        (Mode::Text, r"\cancel{word} x", 5, 0, 1, "word", 4),
        (math, r"a&=b & c&=d", 6, 0, 0, "c", 1),
    ] {
        let t = e
            .typeset(mode, src)
            .unwrap_or_else(|err| panic!("{src}: {err}"));
        assert_eq!(
            (
                t.layout.glyphs.len(),
                t.layout.rules.len(),
                t.layout.paths.len()
            ),
            (glyphs, rules, paths),
            "family shape of {src:?}"
        );
        assert_eq!(t.subs.len(), glyphs + rules + paths, "{src:?}");
        let hits: usize = t.occurrences(needle).iter().map(Vec::len).sum();
        assert_eq!(hits, selected, "{src:?} selecting {needle:?}");
    }
}

#[test]
fn spans_select_submobjects_by_source_identity() {
    let e = engine();
    let t = e
        .typeset(Mode::Math(Style::Display), r"e^{i\pi} + 1 = 0")
        .unwrap();
    // t2c("\pi"): exactly one occurrence, exactly one glyph submobject.
    let pi = t.occurrences(r"\pi");
    assert_eq!(pi.len(), 1);
    assert_eq!(pi[0].len(), 1);
    // The ordinal indexes a glyph whose char is π.
    let ord = pi[0][0];
    match t.subs[ord].prim {
        fmn_tex::Prim::Glyph(i) => assert_eq!(t.layout.glyphs[i].ch, 'π'),
        other => panic!("expected a glyph, got {other:?}"),
    }
    // "i": the exponent's i only — never the i inside \pi. Byte-level
    // occurrences include \pi's interior, but selection by containment
    // yields nothing there (the π glyph's span is the whole command).
    let eyes = t.occurrences("i");
    let selected: usize = eyes.iter().map(Vec::len).sum();
    assert_eq!(selected, 1);
    // isolate= over a compound substring picks up its whole family.
    let one = t.occurrences("1");
    assert_eq!(one.len(), 1);
}

#[test]
fn compact_selection_matches_layout_selection_in_emission_order() {
    let e = engine();
    for source in [
        r"e^{i\pi} + 1 = 0",
        r"\frac{x}{y}+\sqrt{x}",
        r"\overbrace{x+y}+\sin x",
        r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}",
    ] {
        let typeset = e.typeset(Mode::Math(Style::Display), source).unwrap();
        let boundaries: Vec<_> = source
            .char_indices()
            .map(|(offset, _)| offset)
            .chain(std::iter::once(source.len()))
            .collect();
        for (index, &start) in boundaries.iter().enumerate() {
            for &end in &boundaries[index..] {
                let span = fmn_tex::Span::new(start, end);
                let selected = typeset.layout.select(span);
                // Independent oracle: the original layout selector, translated
                // through actual emitted primitive identities.
                let expected: Vec<_> = typeset
                    .subs
                    .iter()
                    .enumerate()
                    .filter_map(|(ordinal, sub)| {
                        let hit = match sub.prim {
                            fmn_tex::Prim::Glyph(i) => selected.glyphs.contains(&i),
                            fmn_tex::Prim::Rule(i) => selected.rules.contains(&i),
                            fmn_tex::Prim::Path(i) => selected.paths.contains(&i),
                        };
                        hit.then_some(ordinal)
                    })
                    .collect();
                assert_eq!(typeset.select(span), expected, "{source:?}: {start}..{end}");
            }
        }
    }
}

/// The primitive kinds a needle selects, flattened over its occurrences.
fn kinds(t: &Typeset, needle: &str) -> Vec<&'static str> {
    t.occurrences(needle)
        .into_iter()
        .flatten()
        .map(|ord| match t.subs[ord].prim {
            fmn_tex::Prim::Glyph(_) => "glyph",
            fmn_tex::Prim::Rule(_) => "rule",
            fmn_tex::Prim::Path(_) => "path",
        })
        .collect()
}

#[test]
fn a_command_keyword_selects_the_ink_it_draws() {
    // fm-5wq.22: the Reference selects a fraction bar by `\over`/`\frac`
    // and a radical by `\sqrt`; argument ink keeps its own spans.
    let e = engine();
    let math = |source: &str| e.typeset(Mode::Math(Style::Display), source).unwrap();

    let over = math(r"a \over b");
    assert_eq!(kinds(&over, r"\over"), ["rule"]);
    assert_eq!(kinds(&over, "a"), ["glyph"]);

    let frac = math(r"\frac{a}{b}");
    assert_eq!(kinds(&frac, r"\frac"), ["rule"]);
    assert_eq!(
        kinds(&frac, r"\frac{a}{b}").len(),
        3,
        "the whole construct still selects all"
    );

    let root = math(r"\sqrt{x}");
    let radical = kinds(&root, r"\sqrt");
    assert_eq!(radical.len(), 2, "radical sign and vinculum: {radical:?}");
    assert!(radical.contains(&"rule"));
    assert_eq!(kinds(&root, "x"), ["glyph"]);

    // Nesting: each keyword owns only its own construct's ink.
    let nested = math(r"\frac{\sqrt{x}}{2}");
    assert_eq!(kinds(&nested, r"\frac"), ["rule"]);
    assert_eq!(kinds(&nested, r"\sqrt").len(), 2);
    // An infix \over whose group opens with another command.
    let grouped = math(r"{\sqrt{x} \over 2}");
    assert_eq!(kinds(&grouped, r"\over"), ["rule"]);
    assert_eq!(kinds(&grouped, r"\sqrt").len(), 2);

    // Only the real infix owns the bar. A comment may contain a false
    // infix or an unmatched grouping brace, including after UTF-8 text.
    for comment in [r"\over", "{", "α }"] {
        let source = format!("a % {comment}\n \\over b");
        let t = math(&source);
        let start = source.rfind(r"\over").unwrap();
        let bar = t
            .subs
            .iter()
            .find(|s| matches!(s.prim, fmn_tex::Prim::Rule(_)))
            .unwrap();
        assert_eq!(bar.span, fmn_tex::Span::new(start, start + 5));
    }

    // Keyword boundaries: \over never matches \overline's rule.
    let line = math(r"\overline{AB}");
    assert!(kinds(&line, r"\over").is_empty());
    assert_eq!(kinds(&line, r"\overline"), ["rule"]);

    let hat = math(r"\hat x");
    assert_eq!(kinds(&hat, r"\hat").len(), 1);
    assert_eq!(kinds(&hat, "x"), ["glyph"]);

    // Text mode islands follow the same rule.
    let text = e.typeset(Mode::Text, r"so $a \over b$ here").unwrap();
    assert_eq!(kinds(&text, r"\over"), ["rule"]);
}

#[test]
fn selecting_a_construction_preserves_its_arguments_and_dvi_piece_order() {
    let engine = engine();
    for (source, keyword, owned) in [
        (r"\binom{n}{k}", r"\binom", vec![0, 3]),
        (r"\tbinom{n}{k}", r"\tbinom", vec![0, 3]),
        (r"\dbinom{n}{k}", r"\dbinom", vec![0, 3]),
        (r"{n\choose k}", r"\choose", vec![0, 3]),
        (r"\genfrac{[}{]}{1pt}{}{n}{k}", r"\genfrac", vec![0, 2, 4]),
        (r"\boxed{n+k}", r"\boxed", vec![0, 1, 5, 6]),
        (r"\cancel{n+k}", r"\cancel", vec![0]),
        (r"\bcancel{n+k}", r"\bcancel", vec![0]),
        (r"\xcancel{n+k}", r"\xcancel", vec![0]),
        (r"\xrightarrow[k]{n}", r"\xrightarrow", vec![1]),
        (r"\xmapsto[k]{n}", r"\xmapsto", vec![1]),
    ] {
        let t = engine.typeset(Mode::Math(Style::Display), source).unwrap();
        assert_eq!(t.occurrences(keyword), [owned.clone()], "{source}");
        for argument in ["n", "k"] {
            let selected: Vec<_> = t.occurrences(argument).into_iter().flatten().collect();
            assert_eq!(selected.len(), 1, "{source}: {argument}");
            assert!(!owned.contains(&selected[0]), "{source}: {argument}");
        }
        let cached = Typeset::from_bytes(&t.to_bytes().unwrap()).unwrap();
        assert_eq!(cached.occurrences(keyword), [owned], "{source}");
    }
}

#[test]
fn fraction_operators_only_own_ink_in_their_math_list() {
    let engine = engine();
    let math = |source: &str| engine.typeset(Mode::Math(Style::Display), source).unwrap();
    let nested = math(r"{\left(a\over b\right)\over c}");
    assert_eq!(nested.occurrences(r"\over"), [vec![2], vec![5]]);
    let chosen = math(r"{\left(a\over b\right)\choose c}");
    assert_eq!(chosen.occurrences(r"\over"), [vec![3]]);
    assert_eq!(chosen.occurrences(r"\choose"), [vec![0, 7]]);
    // The default physics pack makes ordinary punctuation an argument.
    // Its inner fraction still has its own native span and DVI position.
    let sine = math(r"{\sin(a\over b)\over c}");
    assert_eq!(sine.occurrences(r"\over"), [vec![5], vec![8]]);
    let exponential = math(r"{\exp(a\over b)\choose c}");
    assert_eq!(exponential.occurrences(r"\over"), [vec![6]]);
    assert_eq!(exponential.occurrences(r"\choose"), [vec![0, 10]]);
    let inside = math(r"{a\over\left(b\choose c\right)}");
    assert_eq!(kinds(&inside, r"\over"), ["rule"]);
    assert_eq!(kinds(&inside, r"\choose"), ["glyph", "glyph"]);
    let matrix = math(r"\begin{bmatrix}a\over b\end{bmatrix}");
    assert_eq!(matrix.occurrences(r"\over"), [vec![2]]);
    let root = math("\\sqrt % literal ] and \\choose\n [a\\over b]{x}");
    assert_eq!(root.occurrences(r"\over"), [vec![1]]);
    assert_eq!(root.occurrences(r"\sqrt"), [vec![3, 4]]);
    assert!(kinds(&root, r"\choose").is_empty());
    let arrow = math(r"\xrightarrow[a\over b]{x}");
    assert_eq!(kinds(&arrow, r"\xrightarrow"), ["path"]);
    assert_eq!(kinds(&arrow, r"\over"), ["rule"]);
    // An ordinary '[' opens no math group and may belong to the numerator.
    assert_eq!(kinds(&math(r"[a\over b]"), r"\over"), ["rule"]);
}

#[test]
fn textext_mode_typesets_the_mainland_contract() {
    let e = engine();
    let t = e
        .typeset(Mode::Text, r"the area $\pi r^2$ of a \textbf{circle}")
        .unwrap();
    assert!(!t.layout.glyphs.is_empty());
    // The math island's π is selectable by source identity.
    let pi = t.occurrences(r"\pi");
    assert_eq!(pi.len(), 1);
    assert!(!pi[0].is_empty());
}

// ---------------------------------------------------------------------------
// The cache: round trip, bit-identity, key sensitivity
// ---------------------------------------------------------------------------

#[test]
fn cache_round_trip_is_bit_identical_and_skips_relayout() {
    let store = store();
    let e = engine().with_cache(&store).unwrap();
    let src = r"\left(\frac{a}{x}\right) + \begin{pmatrix} 1 & 0 \\ 0 & 1 \end{pmatrix}";

    let cold = e.typeset(Mode::Math(Style::Display), src).unwrap();
    let warm = e.typeset(Mode::Math(Style::Display), src).unwrap();
    // A hit is definitionally equivalent: bit-for-bit equal layout,
    // including every f64 and every span.
    assert_eq!(cold, warm);

    // The payload really came from the cache: the namespace holds the key.
    let key = e
        .cache_key(Mode::Math(Style::Display), src)
        .expect("small source has a canonical cache key");
    let ns = store
        .namespace(
            "typeset",
            fmn_tex::TYPESET_FORMAT_VERSION,
            NamespacePolicy::default(),
        )
        .unwrap();
    let bytes = ns.get(&key).unwrap().expect("cached entry");
    assert_eq!(Typeset::from_bytes(&bytes).unwrap(), cold);
}

#[test]
fn the_codec_round_trips_exactly() {
    let e = engine();
    for src in [
        "=",
        r"e^{i\pi} + 1 = 0",
        r"\sqrt[3]{x+1}",
        r"\left\{ \frac{1}{2} \right\}",
        r"\begin{cases} x & x > 0 \\ -x & x \le 0 \end{cases}",
        r"\widehat{abc}",
        // Version 3's colour table: glyphs, a rule and nested scopes.
        r"\color{red} x + \textcolor{blue}{y}",
        r"\color[RGB]{0,128,255}\frac{a}{\color{orange!50!black} b}",
    ] {
        let t = e.typeset(Mode::Math(Style::Display), src).unwrap();
        let back = Typeset::from_bytes(&t.to_bytes().unwrap()).expect(src);
        assert_eq!(t, back, "codec drift for {src:?}");
    }
}

#[test]
fn the_codec_preserves_the_v3_bytes_for_valid_values() {
    let t = Typeset::new("x".to_owned(), fmn_tex::Layout::default()).unwrap();
    let mut expected = MAGIC_V3.to_vec();
    expected.extend_from_slice(&1_u32.to_le_bytes());
    expected.push(b'x');
    // Then width, height, depth and the glyph, rule, path, emission-order,
    // colour and submobject counts, all zero.
    expected.resize(61, 0);

    assert_eq!(t.to_bytes().unwrap(), expected);
}

#[test]
fn the_codec_refuses_a_noncanonical_colour_table() {
    let e = engine();
    let t = e
        .typeset(Mode::Math(Style::Display), r"\color{red} a + b")
        .unwrap();
    let colored = t.layout.glyphs.iter().filter(|g| g.color.is_some()).count();
    assert_eq!(colored, 3);
    let bytes = t.to_bytes().unwrap();
    // The colour table: a u32 count, then 29-byte entries, before the
    // four-byte submobject count.
    let table = bytes.len() - 4 - 29 * colored;
    let entry = |i: usize| table + 29 * i;
    let refused = |bytes: &[u8]| {
        matches!(
            Typeset::from_bytes(bytes),
            Err(TypesetError::NonCanonical {
                field: "colour table" | "colour channel",
                ..
            })
        )
    };
    // Entries out of order.
    let mut swapped = bytes.clone();
    let first: Vec<u8> = swapped[entry(0)..entry(1)].to_vec();
    let second: Vec<u8> = swapped[entry(1)..entry(2)].to_vec();
    swapped[entry(0)..entry(1)].copy_from_slice(&second);
    swapped[entry(1)..entry(2)].copy_from_slice(&first);
    assert!(refused(&swapped));
    // An index past the glyph table.
    let mut past = bytes.clone();
    past[entry(2) + 1..entry(2) + 5].copy_from_slice(&99_u32.to_le_bytes());
    assert!(refused(&past));
    // A channel outside 0..1, and one that is not finite.
    for bad in [2.0_f64, f64::NAN] {
        let mut channel = bytes.clone();
        channel[entry(0) + 5..entry(0) + 13].copy_from_slice(&bad.to_bits().to_le_bytes());
        assert!(refused(&channel), "{bad}");
    }
    assert_eq!(Typeset::from_bytes(&bytes).unwrap(), t);
}

#[test]
fn the_codec_refuses_a_noncanonical_public_submobject_table() {
    let e = engine();
    let mut t = e.typeset(Mode::Math(Style::Display), "x").unwrap();
    assert!(!t.subs.is_empty());
    t.subs[0].prim = fmn_tex::Prim::Glyph(usize::MAX);

    assert!(matches!(
        t.to_bytes(),
        Err(TypesetError::NonCanonical {
            field: "submobject table",
            ..
        })
    ));
}

/// fm-aia1: submobjects follow TeX's emission order, as the Reference's do
/// (measured on 6199a00d): `G` a glyph, `R` a rule, `P` a drawn path.
#[test]
fn submobjects_follow_tex_emission_order() {
    let e = engine();
    let kinds = |src: &str| -> String {
        let t = e.typeset(Mode::Math(Style::Display), src).unwrap();
        t.subs
            .iter()
            .map(|sub| match sub.prim {
                fmn_tex::Prim::Glyph(_) => 'G',
                fmn_tex::Prim::Rule(_) => 'R',
                fmn_tex::Prim::Path(_) => 'P',
            })
            .collect()
    };
    // d, =, s, the fraction bar, the surd (a glyph or a drawn path), its
    // bar, then the radicand.
    let fraction = kinds(r"d = \frac{s}{\sqrt{\sigma_1^2 + \sigma_2^2}}");
    assert_eq!(&fraction[..4], "GGGR", "{fraction}");
    assert!(matches!(&fraction[4..6], "GR" | "PR"), "{fraction}");
    assert!(fraction[6..].chars().all(|c| c == 'G'), "{fraction}");
    // Upper limit, operator, lower limit: the sum sign is the second
    // submobject, after N.
    let t = e
        .typeset(Mode::Math(Style::Display), r"\sum_{n=1}^{N} n")
        .unwrap();
    let chars: Vec<char> = t
        .subs
        .iter()
        .map(|sub| match sub.prim {
            fmn_tex::Prim::Glyph(g) => t.layout.glyphs[g].ch,
            _ => '?',
        })
        .collect();
    assert_eq!(chars.iter().collect::<String>(), "N∑n=1n");
}

/// fm-fm-long-arrows-joinrel-r11-b2c5: TeX builds the long arrows from
/// shorter relations, and the Reference's Tex has their pieces as separate
/// submobjects (fm-aia1's piece-count table), so every later index matches.
#[test]
fn long_arrows_are_the_references_pieces() {
    let e = engine();
    for (src, pieces) in [
        (r"a\longrightarrow b", "a−→b"),
        (r"a\Longrightarrow b", "a=⇒b"),
        (r"a\longleftrightarrow b", "a←→b"),
        (r"x\mapsto y", "x↦→y"),
    ] {
        let t = e.typeset(Mode::Math(Style::Display), src).unwrap();
        let chars: String = t
            .subs
            .iter()
            .map(|sub| match sub.prim {
                fmn_tex::Prim::Glyph(g) => t.layout.glyphs[g].ch,
                _ => '?',
            })
            .collect();
        assert_eq!(chars, pieces, "{src}");
    }
}

#[test]
fn the_codec_refuses_a_broken_emission_order() {
    let e = engine();
    let t = e
        .typeset(Mode::Math(Style::Display), r"\frac{1}{2}")
        .unwrap();
    // A repeated primitive is refused on encode.
    let mut repeated = t.clone();
    repeated.layout.order[1] = repeated.layout.order[0];
    assert!(matches!(
        repeated.to_bytes(),
        Err(TypesetError::NonCanonical {
            field: "emission order",
            ..
        })
    ));
    // An undefined primitive tag is refused on decode. The order table
    // comes before the (here empty) colour table's four-byte count and the
    // four-byte submobject count.
    let mut bytes = t.to_bytes().unwrap();
    let entries = t.layout.order.len();
    let first_tag = bytes.len() - 4 - 4 - 5 * entries;
    bytes[first_tag] = 7;
    assert!(matches!(
        Typeset::from_bytes(&bytes),
        Err(TypesetError::NonCanonical {
            field: "emission order",
            ..
        })
    ));
}

#[test]
fn the_codec_refuses_spans_that_do_not_fit_its_wire_width() {
    let e = engine();
    let mut t = e.typeset(Mode::Math(Style::Display), "x").unwrap();
    let wide = fmn_tex::Span::new(usize::MAX, usize::MAX);
    t.layout.glyphs[0].span = wide;
    t.subs[0].span = wide;

    assert!(matches!(
        t.to_bytes(),
        Err(TypesetError::IntegerOutOfRange {
            field: "glyph span start",
            value: usize::MAX,
        })
    ));
}

#[test]
fn corrupt_cache_payloads_decode_to_none_never_panic() {
    let e = engine();
    let t = e
        .typeset(Mode::Math(Style::Display), r"\frac{a}{b}")
        .unwrap();
    let good = t.to_bytes().unwrap();
    // Truncations at every prefix; a flipped tag byte; garbage.
    for cut in 0..good.len().min(200) {
        let _ = Typeset::from_bytes(&good[..cut]); // must not panic
    }
    assert!(Typeset::from_bytes(b"not a typeset").is_err());
    let mut bad = good.clone();
    if let Some(b) = bad.last_mut() {
        *b ^= 0xff;
    }
    let _ = Typeset::from_bytes(&bad); // may decode or not; must not panic
}

#[test]
fn impossible_declared_counts_fail_before_collection_reservation() {
    let mut bytes = MAGIC_V3.to_vec();
    bytes.extend_from_slice(&0_u32.to_le_bytes()); // empty source
    bytes.extend_from_slice(&0_f64.to_bits().to_le_bytes());
    bytes.extend_from_slice(&0_f64.to_bits().to_le_bytes());
    bytes.extend_from_slice(&0_f64.to_bits().to_le_bytes());
    bytes.extend_from_slice(&u32::MAX.to_le_bytes());

    assert!(matches!(
        Typeset::from_bytes(&bytes),
        Err(TypesetError::ImpossibleCount {
            field: "glyphs",
            count,
            minimum_item_bytes: 44,
            remaining_bytes: 0,
        }) if count == usize::try_from(u32::MAX).unwrap()
    ));
}

#[test]
fn cache_keys_are_sensitive_to_every_semantic_input() {
    let base = engine();
    let src = r"a \minus b";
    let k = |e: &TexEngine, mode: Mode| {
        e.cache_key(mode, src)
            .expect("small source has a canonical cache key")
    };

    // Mode and style separate.
    assert_ne!(
        k(&base, Mode::Math(Style::Display)),
        k(&base, Mode::Math(Style::Text))
    );
    assert_ne!(k(&base, Mode::Math(Style::Display)), k(&base, Mode::Text));
    // Source separates.
    assert_ne!(
        base.cache_key(Mode::Text, "a"),
        base.cache_key(Mode::Text, "b")
    );

    // A pack change separates (the fingerprint folds the macro table in):
    // the same source under empty vs default pack must miss.
    let empty_pack = TexEngine::new("fmd-math/pack/empty", None).unwrap();
    assert_ne!(
        k(&base, Mode::Math(Style::Display)),
        k(&empty_pack, Mode::Math(Style::Display))
    );

    // A caller macro layered over the pack separates too.
    let mut extra = MacroSet::new();
    extra.define("half", 1, r"\frac{#1}{2}").unwrap();
    let with_extra = TexEngine::new("fmd-math/pack/default", Some(&extra)).unwrap();
    assert_ne!(
        k(&base, Mode::Math(Style::Display)),
        k(&with_extra, Mode::Math(Style::Display))
    );
    // And the layered macro actually expands.
    let t = with_extra
        .typeset(Mode::Math(Style::Display), r"\half{x}")
        .unwrap();
    assert!(t.layout.rules.len() == 1, "the macro's fraction bar");
}

#[test]
fn pack_content_ids_resolve_and_drift_is_named() {
    let e = TexEngine::new("fmd-math/pack/basic", None).unwrap();
    assert_eq!(e.pack_content_id(), "fmd-math/pack/basic");
    match TexEngine::new("fmd-math/pack/nonexistent", None) {
        Err(fmn_tex::TexError::UnknownPack { content_id }) => {
            assert_eq!(content_id, "fmd-math/pack/nonexistent");
        }
        other => panic!("expected UnknownPack, got {other:?}"),
    }
}

#[test]
fn config_template_wires_through_the_registry() {
    use fmn_config::config::Layer;
    let registry = fmn_config::PackRegistry::builtin();
    let resolved = fmn_config::Config::resolve(&[], None).unwrap();
    let e = TexEngine::from_config(&resolved.config, &registry).unwrap();
    assert_eq!(e.pack_content_id(), "fmd-math/pack/default");
    // The pack's \minus works end to end from config.
    let t = e
        .typeset(Mode::Math(Style::Display), r"a \minus b")
        .unwrap();
    assert!(t.layout.glyphs.iter().any(|g| g.ch == '−'));

    // An out-of-tier template is the registry's named refusal.
    let ctex = fmn_config::Config::resolve(
        &[Layer {
            name: "u",
            text: "tex:\n  template: \"ctex\"\n",
        }],
        None,
    )
    .unwrap();
    match TexEngine::from_config(&ctex.config, &registry) {
        Err(fmn_tex::TexError::Pack(e)) => {
            assert!(e.to_string().contains("no native preamble pack"), "{e}");
        }
        other => panic!("expected the pack refusal, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// The preflight
// ---------------------------------------------------------------------------

#[test]
fn preflight_warms_the_cache_in_parallel_and_collects_errors() {
    let store = store();
    let e = engine().with_cache(&store).unwrap();
    let items: Vec<(Mode, &str)> = vec![
        (Mode::Math(Style::Display), r"e^{i\pi} + 1 = 0"),
        (Mode::Math(Style::Display), r"\frac{d}{dx} \sin x"),
        (Mode::Math(Style::Display), r"\dx"), // still-pending tier-2: fails
        (Mode::Text, r"area $\pi r^2$"),
        (
            Mode::Math(Style::Display),
            r"\begin{pmatrix} 1 \\ 0 \end{pmatrix}",
        ),
    ];
    let outcomes = e.preflight(&items).expect("preflight result storage");
    assert_eq!(outcomes.len(), items.len());
    // Per-string outcomes, in order; the tier-2 string fails precisely
    // without aborting the batch.
    assert!(outcomes[0].is_ok());
    assert!(outcomes[1].is_ok());
    let err = outcomes[2].as_ref().unwrap_err();
    assert!(err.to_string().contains("tier T2"), "{err}");
    assert!(outcomes[3].is_ok());
    assert!(outcomes[4].is_ok());

    // The cache is warm: every successful string hits without re-layout.
    let ns = store
        .namespace(
            "typeset",
            fmn_tex::TYPESET_FORMAT_VERSION,
            NamespacePolicy::default(),
        )
        .unwrap();
    for (i, (mode, src)) in items.iter().enumerate() {
        let key = e
            .cache_key(*mode, src)
            .expect("small source has a canonical cache key");
        let cached = ns.get(&key).unwrap();
        assert_eq!(
            cached.is_some(),
            outcomes[i].is_ok(),
            "cache state mismatch for {src:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// The error surface at construction time
// ---------------------------------------------------------------------------

#[test]
fn construct_errors_surface_named_and_tier_tagged() {
    let e = engine();
    // The pending tier-2 example advances as constructs graduate (fm-j5t).
    let err = e.typeset(Mode::Math(Style::Display), r"\dx").unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains(r"`\dx` is not yet supported"), "{msg}");
    assert!(msg.contains("tier T2"), "{msg}");
    assert!(msg.contains("fm-j5t"), "tracked-at pointer: {msg}");

    // A genuinely malformed structure (a double superscript) is a
    // byte-positioned refusal. (`\frac{1}{` is NOT an error: the
    // SingleStringTex fragment tolerance lets end-of-input close open
    // arguments — each literal argument may be a piece of a balanced
    // whole.)
    let err = e.typeset(Mode::Math(Style::Display), r"a^b^c").unwrap_err();
    assert!(err.to_string().contains("malformed"), "{err}");
    assert!(
        e.typeset(Mode::Math(Style::Display), r"\frac{1}{").is_ok(),
        "fragment tolerance holds"
    );
}
