//! Public native import, animation and rendering of SVG stylesheets and markers.

#[path = "support/svg_stylesheets.rs"]
mod svg_stylesheets;

#[test]
fn stylesheet_imports_match_authored_paints_at_every_worker_count() {
    let witness = svg_stylesheets::verify().expect("embedded SVG stylesheet render witness");
    assert_eq!(witness.frames, 36);
    assert_eq!(witness.marker_frames, 24);
    assert_ne!(witness.first, witness.last);
    assert_ne!(witness.marker_first, witness.marker_last);
    assert_ne!(witness.clipped_marker_first, witness.clipped_marker_last);
}
