//! fm-ydw acceptance: fmd-font's decoded glyph outlines round-trip into
//! W2's `QuadPath` with zero geometric loss — every decoded segment maps
//! 1:1 onto a shared-anchor quad curve, extents survive exactly, closure
//! survives exactly, and the arc length the fmn-geom table computes equals
//! an independent sum over the decoded segments. This is the seam Scribe
//! (fmn-text/fmn-tex) builds on: TrueType outlines are already quadratic,
//! so the conversion is transcription, not approximation.

use fmd_font::Font;
use fmd_font::outline::{GlyphOutline, Segment};
use fmn_core::types::Vec3;
use fmn_geom::QuadPath;
use fmn_geom::arclength::{ArcLengthTable, quadratic_arc_length};
use fmn_text::{FontBook, TextRequest, glyph_quadpath, layout_text};

fn v(x: f64, y: f64) -> Vec3 {
    [x, y, 0.0]
}

/// Transcribe a decoded outline into one QuadPath (one subpath per
/// contour), 1:1: lines keep their midpoint handle, quads keep their
/// control point verbatim.
fn to_quadpath(outline: &GlyphOutline) -> QuadPath {
    let mut path = QuadPath::new();
    for contour in &outline.contours {
        path.start_new_path(v(contour.start.x, contour.start.y));
        for seg in &contour.segments {
            match seg {
                Segment::Line { to } => {
                    path.add_line_to(v(to.x, to.y), true).expect("line appends");
                }
                Segment::Quad { ctrl, to } => {
                    path.add_quadratic_bezier_curve_to(v(ctrl.x, ctrl.y), v(to.x, to.y), true)
                        .expect("quad appends");
                }
            }
        }
    }
    path
}

/// Independent arc-length: sum the decoded segments directly.
fn decoded_arc_length(outline: &GlyphOutline) -> f64 {
    let mut total = 0.0;
    for contour in &outline.contours {
        let mut cursor = contour.start;
        for seg in &contour.segments {
            match seg {
                Segment::Line { to } => {
                    total += ((to.x - cursor.x).powi(2) + (to.y - cursor.y).powi(2)).sqrt();
                }
                Segment::Quad { ctrl, to } => {
                    total += quadratic_arc_length(
                        v(cursor.x, cursor.y),
                        v(ctrl.x, ctrl.y),
                        v(to.x, to.y),
                    );
                }
            }
            cursor = seg.to();
        }
    }
    total
}

fn cm() -> Font {
    Font::parse(fmd_font::bundled::CM_REGULAR.to_vec()).expect("bundled CM parses")
}

#[test]
fn cm_glyphs_roundtrip_into_quadpath_losslessly() {
    let font = cm();
    let book = FontBook::bundled().unwrap();
    for ch in ['H', 'o', 'i', 'g', '&', 'é', 'ç', '$'] {
        let gid = font.glyph_index(ch);
        assert_ne!(gid, 0, "CM must map {ch:?}");
        let outline = font.glyph_outline(gid).expect("glyph decodes");
        let path = to_quadpath(&outline);

        // 1:1 curve mapping: every decoded segment became exactly one quad
        // curve (lines ride as midpoint-handle quads — the same point set),
        // plus one shared-anchor break curve per additional contour (the
        // model marks a subpath boundary as a degenerate curve).
        let decoded_segments: usize = outline.contours.iter().map(|c| c.segments.len()).sum();
        let separators = outline.contours.len() - 1;
        assert_eq!(
            path.num_curves(),
            decoded_segments + separators,
            "{ch:?}: segment count changed in transcription"
        );

        // Closure survives: the decoder guarantees every contour ends on
        // its start, so the path's last subpath must read as closed.
        assert!(path.is_closed(), "{ch:?}: contour closure lost");
        assert_eq!(
            path.subpaths().len(),
            outline.contours.len(),
            "{ch:?}: contour count changed"
        );

        // Extents survive exactly: the path's point set (anchors + handles)
        // spans the same box as the decoded outline — f64 transcription,
        // no rounding anywhere.
        let ext = outline.extents().expect("drawable glyph has extents");
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for p in path.points() {
            x0 = x0.min(p[0]);
            y0 = y0.min(p[1]);
            x1 = x1.max(p[0]);
            y1 = y1.max(p[1]);
        }
        assert_eq!([x0, y0, x1, y1], ext, "{ch:?}: extents drifted");

        // BN-03: a contour break occupies a curve slot but draws no ink.
        let table = ArcLengthTable::for_path(&path);
        let mut curve_index = 0;
        for contour in outline.contours.iter().take(separators) {
            curve_index += contour.segments.len();
            assert_eq!(table.curve_lengths()[curve_index], 0.0, "{ch:?}: pen-up");
            curve_index += 1;
        }
        let table_total = table.total();
        let expected_total = decoded_arc_length(&outline);
        assert!(expected_total > 0.0, "{ch:?}: degenerate outline");
        let rel = (table_total - expected_total).abs() / expected_total;
        assert!(
            rel < 1e-12,
            "{ch:?}: arc length drifted through the round-trip: table {table_total} vs expected {expected_total}"
        );

        // Exercise Scribe's actual em-scaled, orientation-normalized glyph
        // transcription against the same independent font-unit measurement.
        let source = ch.to_string();
        let layout = layout_text(&book, &TextRequest::plain(&source)).unwrap();
        let [glyph] = layout.glyphs.as_slice() else {
            panic!("{ch:?}: expected one placed glyph");
        };
        assert_eq!(glyph.gid, gid);
        let native = glyph_quadpath(&book, glyph).unwrap();
        assert_eq!(native.subpaths().len(), outline.contours.len());
        let native_total = native.get_arc_length() * f64::from(font.units_per_em);
        assert!(
            (native_total - expected_total).abs() / expected_total < 1e-12,
            "{ch:?}"
        );
    }
}

#[test]
fn every_bundled_face_is_consumable_from_fmn() {
    // The §11.1 sovereignty check at the seam: all four bundled families
    // parse and yield decodable outlines through the pinned dependency —
    // nothing about typesetting will depend on host fonts.
    for (name, bytes) in fmd_font::bundled::ALL_FACES {
        let font = Font::parse(bytes.to_vec())
            .unwrap_or_else(|e| panic!("bundled face {name} failed to parse: {e}"));
        let mut decoded = 0usize;
        for gid in 0..font.num_glyphs.min(48) {
            if font.glyph_outline(gid).is_ok() {
                decoded += 1;
            }
        }
        assert!(decoded > 0, "{name}: no decodable glyphs");
    }
}
