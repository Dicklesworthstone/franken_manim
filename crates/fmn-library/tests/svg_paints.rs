use fmn_library::VMobject;
use fmn_library::svg::{SvgPaintOverrides, svg_mobject_with_paints};

fn build(source: &str) -> VMobject {
    svg_mobject_with_paints(source.as_bytes(), SvgPaintOverrides::default()).unwrap()
}

#[test]
fn marker_paints_join_the_editable_family_after_their_dashed_host() {
    let source = r##"<svg><defs>
      <marker id="arrow" markerUnits="userSpaceOnUse" overflow="visible">
        <path fill="context-stroke" d="M0 0L-2 -1L-2 1Z"/>
      </marker>
    </defs><path fill="none" stroke="red" stroke-opacity=".4" opacity=".5"
      stroke-dasharray="2 2" d="M0 0L10 0" marker-end="url(#arrow)"/></svg>"##;
    let family = build(source);
    assert_eq!(
        family.children().len(),
        2,
        "one host and its expanded marker"
    );
    let host = &family.children()[0];
    let arrow = &family.children()[1];
    assert!(
        host.children().len() > 2,
        "the authored host remains dashed"
    );
    for dash in &host.children()[1..] {
        assert_eq!(dash.style().stroke_opacity, 0.2);
        assert_eq!(dash.style().fill_opacity, 0.0);
    }
    assert_eq!(
        arrow.style().fill_color,
        fmn_core::color::Srgb::from_rgb8(255, 0, 0)
    );
    assert_eq!(
        arrow.style().fill_opacity,
        0.5,
        "context paint does not inherit stroke-opacity"
    );
    assert_eq!(arrow.style().stroke_opacity, 0.0);
    assert_eq!(arrow.points()[0], [10.0, 0.0, 0.0]);
    assert!((area(arrow).abs() - 2.0).abs() < 1e-8);
    let moved = family.clone().shifted([3.0, 4.0, 0.0]);
    assert_eq!(moved.children()[1].points()[0], [13.0, 4.0, 0.0]);
    assert_eq!(family.children()[1].points()[0], [10.0, 0.0, 0.0]);
}

#[test]
fn marker_context_paints_are_resolved_before_explicit_constructor_overrides() {
    let source = br##"<svg><defs>
      <marker id="arrow" markerUnits="userSpaceOnUse" overflow="visible">
        <path fill="context-stroke" d="M0 0L-2 -1L-2 1Z"/>
      </marker>
    </defs><line x2="10" stroke="red" marker-end="url(#arrow)"/></svg>"##;
    let blue = fmn_core::color::Srgb::from_rgb8(0, 0, 255);
    let family = svg_mobject_with_paints(
        source,
        SvgPaintOverrides {
            fill_color: Some(blue),
            fill_opacity: Some(0.75),
            stroke_width: Some(0.0),
            ..Default::default()
        },
    )
    .unwrap();
    let arrow = &family.children()[1];
    assert_eq!(arrow.style().fill_color, blue);
    assert_eq!(arrow.style().fill_opacity, 0.75);
    assert_eq!(arrow.style().stroke_width, 0.0);
    assert_eq!(arrow.points()[0], [10.0, 0.0, 0.0]);
}

#[test]
fn clipped_fills_and_holes_match_authored_native_pixels_through_animation_and_worker_counts() {
    use fmn_anim::{Animation, Transform};
    use fmn_core::color::LinearRgba;
    use fmn_mobject::Stage;
    use fmn_render::{
        EngineIdentity, FrameConfig, RetainedFrameRenderer, RetainedFrameRendererConfig, ScreenMap,
        Tiling, Viewport,
    };

    // The clip children overlap with opposite windings. Their union is one
    // rectangle, and must neither erase nor double-paint the overlapping band.
    let clipped = build(
        r##"<svg><defs><clipPath id="c">
          <path d="M1 1H5V5H1Z" fill="none" opacity="0"/>
          <path d="M3 1V5H7V1Z"/>
        </clipPath></defs><g clip-path="url(#c)">
          <rect width="8" height="6" fill="#224488" fill-opacity=".6"/>
          <path fill="#ff4020" fill-opacity=".5" fill-rule="evenodd"
                d="M0 0H8V6H0Z M3 2H5V4H3Z"/>
        </g></svg>"##,
    );
    // This oracle has no clipping references or even-odd normalization. Its
    // coordinates and opposite-winding hole are authored independently.
    let authored = build(
        r##"<svg>
          <path fill="#224488" fill-opacity=".6" d="M1 1H7V5H1Z"/>
          <path fill="#ff4020" fill-opacity=".5"
                d="M1 1H7V5H1Z M3 2V4H5V2Z"/>
        </svg>"##,
    );
    assert_eq!(clipped.children().len(), 2);
    assert!((area(&clipped.children()[0]).abs() - 24.0).abs() < 1e-9);
    assert!((area(&clipped.children()[1]).abs() - 20.0).abs() < 1e-9);
    assert!(
        clipped
            .children()
            .iter()
            .all(|child| child.children().is_empty())
    );

    let render_animation = |family: &VMobject, threads| {
        let mut stage = Stage::new();
        let source = stage.add(family.clone());
        stage.add_to_scene(source).unwrap();
        let target = stage.add(family.clone().shifted([0.75, 0.5, 0.0]));
        let mut animation = Transform::new(source, target);
        animation.begin(&mut stage).unwrap();
        let mut renderer = RetainedFrameRenderer::new(RetainedFrameRendererConfig {
            frame: FrameConfig::new(
                Viewport {
                    width: 112,
                    height: 88,
                },
                ScreenMap {
                    scale: 12.0,
                    origin: [8.0, 8.0],
                    y_up: false,
                },
                LinearRgba {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.0,
                },
            ),
            tiling: Tiling {
                macro_tile: 32,
                fine_tile: 8,
            },
            engine: EngineIdentity::certified(),
            threads,
        })
        .unwrap();
        let mut frames = Vec::new();
        for alpha in [0.0, 0.5, 1.0] {
            animation.interpolate(&mut stage, alpha);
            renderer.render(&stage, 0).unwrap();
            frames.push(renderer.frame().plane(0).to_vec());
        }
        frames
    };
    let reference = render_animation(&authored, 1);
    assert_ne!(
        reference[0], reference[2],
        "the native family must actually move"
    );
    // The renderer's frozen plane is tight linear-light RGBA16F. These interior
    // samples independently check the hole, normal alpha compositing and clip
    // exterior, rather than merely comparing two potentially empty pictures.
    assert_eq!(reference[0].len(), 112 * 88 * 8);
    let alpha_bits = |x: usize, y: usize| {
        let offset = (y * 112 + x) * 8 + 6;
        u16::from_le_bytes([reference[0][offset], reference[0][offset + 1]])
    };
    assert_eq!(alpha_bits(8, 8), 0);
    assert!(
        (0x38cc..=0x38ce).contains(&alpha_bits(56, 44)),
        "hole retains only the .6-alpha blue fill"
    );
    assert!(
        (0x3a65..=0x3a67).contains(&alpha_bits(32, 32)),
        ".5 over .6 has .8 alpha"
    );
    for threads in [1, 4, 16] {
        assert_eq!(
            render_animation(&clipped, threads),
            reference,
            "clipped native pixels with {threads} workers"
        );
    }
}

fn area(mob: &VMobject) -> f64 {
    mob.path()
        .unwrap()
        .subpaths()
        .iter()
        .map(|points| {
            points
                .iter()
                .step_by(2)
                .zip(points.iter().skip(2).step_by(2))
                .map(|(a, b)| (a[0] * b[1] - b[0] * a[1]) / 2.0)
                .sum::<f64>()
        })
        .sum()
}
#[test]
fn even_odd_is_a_native_filled_set_not_the_original_double_winding() {
    let source = r#"<svg><path fill-rule="evenodd" d="M0 0H10V10H0Z M2 2H8V8H2Z"/></svg>"#;
    let svg = build(source);
    assert_eq!(svg.children().len(), 1);
    let fill = &svg.children()[0].children()[0];
    assert!((area(fill).abs() - 64.0).abs() < 1e-8, "{}", area(fill));
    assert_eq!(fill.style().stroke_opacity, 0.0);
}
#[test]
fn coincident_even_odd_fill_cancels_without_erasing_the_stroke() {
    let svg = build(
        r#"<svg><path fill-rule="evenodd" stroke="red" d="M0 0H10V10H0Z M0 0H10V10H0Z"/></svg>"#,
    );
    let layers = svg.children()[0].children();
    assert_eq!(layers.len(), 2);
    assert!(layers[0].points().is_empty());
    assert_eq!(layers[1].style().fill_opacity, 0.0);
    assert_eq!(layers[1].points().len(), 19);
}
#[test]
fn unequal_dashes_odd_lists_offsets_and_moves_use_svg_distance_units() {
    for (pattern, offset, expected) in [
        ("2 1 4 1", 0, vec![(0., 2.), (3., 7.), (8., 10.)]),
        ("2 1 3", 0, vec![(0., 2.), (3., 6.), (8., 9.)]),
        ("2 2", 1, vec![(0., 1.), (3., 5.), (7., 9.)]),
        ("2 2", -1, vec![(1., 3.), (5., 7.), (9., 10.)]),
    ] {
        let svg = build(&format!(
            r#"<svg><path fill="none" stroke="red" stroke-dasharray="{pattern}" stroke-dashoffset="{offset}" d="M0 0H10 M0 5H10"/></svg>"#
        ));
        let layers = &svg.children()[0].children()[1..];
        assert_eq!(layers.len(), 2 * expected.len());
        for (row, group) in layers.chunks(expected.len()).enumerate() {
            for (dash, (a, b)) in group.iter().zip(&expected) {
                assert!((dash.points()[0][0] - a).abs() < 1e-6);
                assert!((dash.points().last().unwrap()[0] - b).abs() < 1e-6);
                // De Casteljau evaluates a constant coordinate via weighted sums;
                // allow its observed one-ULP rounding, not a scene-space drift.
                let y = row as f64 * 5.;
                assert!((dash.points()[0][1] - y).abs() <= 8. * f64::EPSILON * y.abs().max(1.));
            }
        }
    }
}
#[test]
fn dashed_fill_keeps_closed_outline_and_zero_gaps_merge() {
    let svg = build(
        r#"<svg><path fill="blue" stroke="red" stroke-dasharray="3 0 2 4" d="M0 0H10V10H0Z"/></svg>"#,
    );
    let layers = svg.children()[0].children();
    assert!((area(&layers[0]).abs() - 100.).abs() < 1e-8);
    assert_eq!(layers[0].style().stroke_width, 0.);
    assert!(layers[1..].iter().all(|m| m.style().fill_opacity == 0.));
    let line = build(
        r#"<svg><path fill="none" stroke="red" stroke-dasharray="3 0 2 4" d="M0 0H10"/></svg>"#,
    );
    let dashes = &line.children()[0].children()[1..];
    assert_eq!(dashes.len(), 2);
    assert!((dashes[0].points().last().unwrap()[0] - 5.).abs() < 1e-6);
}
#[test]
fn caps_are_not_inserted_at_a_closed_contour_seam() {
    let svg = build(
        r#"<svg><path fill="none" stroke="red" stroke-dasharray="8 4" stroke-dashoffset="2" d="M0 0H10V10H0Z"/></svg>"#,
    );
    let dashes = &svg.children()[0].children()[1..];
    assert_eq!(dashes.len(), 3);
    assert!(dashes.iter().any(|dash| {
        dash.points()
            .iter()
            .skip(1)
            .take(dash.points().len() - 2)
            .any(|p| *p == [0., 0., 0.])
    }));
}
#[test]
fn curved_dashes_measure_arc_length_not_control_polygon_or_curve_index() {
    let svg = build(
        r#"<svg><path fill="none" stroke="red" stroke-dasharray="1 1" d="M0 0Q0 10 10 10"/></svg>"#,
    );
    let dashes = &svg.children()[0].children()[1..];
    for dash in &dashes[..dashes.len() - 1] {
        assert!((dash.path().unwrap().get_arc_length() - 1.).abs() < 1e-7);
    }
}
#[test]
fn caller_overrides_apply_before_paint_layer_split() {
    let svg = svg_mobject_with_paints(
        br#"<svg><path fill="blue" stroke="red" stroke-dasharray="2 2" d="M0 0H10V10H0Z"/></svg>"#,
        SvgPaintOverrides {
            fill_opacity: Some(0.3),
            stroke_opacity: Some(0.6),
            ..Default::default()
        },
    )
    .unwrap();
    let layers = svg.children()[0].children();
    assert_eq!(layers[0].style().fill_opacity, 0.3);
    for stroke in &layers[1..] {
        assert_eq!(stroke.style().fill_opacity, 0.);
        assert_eq!(stroke.style().stroke_opacity, 0.6);
    }
}
#[test]
fn hostile_patterns_fail_before_unbounded_output_and_defaults_stay_unchanged() {
    for pattern in ["0 1", "1e-300 1e-300"] {
        assert!(svg_mobject_with_paints(format!(r#"<svg><path fill="none" stroke="red" stroke-dasharray="{pattern}" d="M0 0H10"/></svg>"#).as_bytes(),Default::default()).is_err());
    }
    let bytes = br#"<svg><rect width="10" height="8" fill="blue" stroke="red"/></svg>"#;
    assert_eq!(
        svg_mobject_with_paints(bytes, Default::default()).unwrap(),
        fmn_library::svg_mobject(bytes).unwrap()
    );
}

#[test]
fn invisible_channels_retain_geometry_for_later_styling() {
    let source=br#"<svg><path fill-rule="evenodd" fill-opacity="0" stroke="red" stroke-opacity="0" stroke-dasharray="2 2" d="M0 0H10V10H0Z M2 2H8V8H2Z"/></svg>"#;
    let built = svg_mobject_with_paints(
        source,
        SvgPaintOverrides {
            stroke_width: Some(0.),
            ..Default::default()
        },
    )
    .unwrap();
    let layers = built.children()[0].children();
    assert!((area(&layers[0]).abs() - 64.).abs() < 1e-8);
    assert!(layers.len() > 3);
    assert!(
        layers
            .iter()
            .all(|layer| layer.style().fill_opacity == 0. && layer.style().stroke_opacity == 0.)
    );
}

#[test]
fn dense_source_paths_do_not_duplicate_all_collapsed_points_for_every_dash() {
    let mut source =
        String::from(r#"<svg><path fill="none" stroke="red" stroke-dasharray="1 1" d="M0 0"#);
    for x in 1..=200 {
        source.push_str(&format!("L{x} 0"));
    }
    source.push_str(r#""/></svg>"#);
    let built = build(&source);
    let pieces = &built.children()[0].children()[1..];
    assert_eq!(pieces.len(), 100);
    assert!(pieces.iter().all(|piece| piece.points().len() <= 7));
    for (i, piece) in pieces.iter().enumerate() {
        assert!((piece.points()[0][0] - (2 * i) as f64).abs() < 1e-8);
        assert!((piece.points().last().unwrap()[0] - (2 * i + 1) as f64).abs() < 1e-8);
        assert!((piece.path().unwrap().get_arc_length() - 1.).abs() < 1e-8);
    }
}

fn cubic_svg(size: f64) -> String {
    format!(
        r#"<svg viewBox="0 0 {size} {size}"><path d="M0 0C{size} 0 0 {size} {size} {size}"/></svg>"#
    )
}

fn normalized_cubic_error(
    source_size: f64,
    height: Option<f64>,
    width: Option<f64>,
) -> (usize, f64) {
    let document =
        fmn_library::svg::svg_document_for_size(cubic_svg(source_size).as_bytes(), height, width)
            .unwrap();
    let family =
        fmn_library::svg::svg_document_with_paints(&document, SvgPaintOverrides::default())
            .unwrap();
    let (min, max) = family.extent().unwrap();
    let span_x = max[0] - min[0];
    let span_y = max[1] - min[1];
    assert!((span_x - source_size).abs() < 1e-10);
    assert!((span_y - source_size).abs() < 1e-10);
    let final_size = width.or(height).unwrap();
    let scale = final_size / source_size;
    let path = &document.shapes[0].path;
    let count = path.num_curves();
    let mut max_error: f64 = 0.0;
    for sample in 0..=8192 {
        let t = f64::from(sample) / 8192.0;
        let curve = (t * count as f64).floor() as usize;
        let curve = curve.min(count - 1);
        let local = t * count as f64 - curve as f64;
        let actual = path.nth_curve_point(curve, local).unwrap();
        let expected = [
            final_size * (3.0 * t - 6.0 * t * t + 4.0 * t * t * t),
            final_size * (3.0 * t * t - 2.0 * t * t * t),
        ];
        let x = actual[0] * scale - expected[0];
        let y = actual[1] * scale - expected[1];
        max_error = max_error.max((x * x + y * y).sqrt());
    }
    (count, max_error)
}

#[test]
fn small_and_large_viewboxes_preserve_the_scene_space_cubic_bound() {
    let tolerance = fmn_geom::cubic::DEFAULT_TOLERANCE_SCENE;
    for source_size in [16.0, 1000.0] {
        let (_, error) = normalized_cubic_error(source_size, Some(4.0), None);
        assert!(
            error <= tolerance,
            "viewBox {source_size}: {error} > {tolerance}"
        );
        let (_, error) = normalized_cubic_error(source_size, Some(4.0), Some(9.0));
        assert!(
            error <= tolerance,
            "width normalization {source_size}: {error} > {tolerance}"
        );
    }
    let plain = fmn_library::svg::SvgDocument::parse(cubic_svg(16.0).as_bytes()).unwrap();
    let (refined_count, _) = normalized_cubic_error(16.0, Some(4.0), None);
    assert!(refined_count > plain.shapes[0].path.num_curves());
}

#[test]
fn sized_svg_import_handles_empty_and_degenerate_axes_without_inventing_geometry() {
    use fmn_library::svg::{SvgDocument, svg_document_for_size};
    let empty = svg_document_for_size(b"<svg/>", Some(4.0), Some(8.0)).unwrap();
    assert!(empty.shapes.is_empty());
    let line = br#"<svg><path d="M0 0H16"/></svg>"#;
    let sized = svg_document_for_size(line, Some(4.0), None).unwrap();
    assert_eq!(
        sized.shapes[0].path.points(),
        SvgDocument::parse(line).unwrap().shapes[0].path.points()
    );
    let source = cubic_svg(16.0);
    let original_size = svg_document_for_size(source.as_bytes(), None, None).unwrap();
    assert_eq!(
        original_size.shapes[0].path.points(),
        SvgDocument::parse(source.as_bytes()).unwrap().shapes[0]
            .path
            .points()
    );
}

#[test]
fn sized_svg_import_refuses_invalid_or_unreachable_size_by_name() {
    use fmn_library::svg::{SvgPaintError, svg_document_for_size};
    let source = cubic_svg(16.0);
    for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::MAX] {
        assert!(matches!(
            svg_document_for_size(source.as_bytes(), Some(invalid), None),
            Err(SvgPaintError::Invalid(_))
        ));
        assert!(matches!(
            svg_document_for_size(source.as_bytes(), None, Some(invalid)),
            Err(SvgPaintError::Invalid(_))
        ));
    }
    assert!(matches!(
        svg_document_for_size(source.as_bytes(), Some(1e38), None),
        Err(SvgPaintError::Document(
            fmn_library::svg::SvgError::Geometry {
                source: fmn_geom::GeomError::ToleranceUnreachable { .. }
            }
        ))
    ));
}

#[test]
fn inherited_defaults_reach_native_fill_and_dash_layers_before_constructor_overrides() {
    use fmn_core::color::Srgb;
    use fmn_library::svg::{SvgDocument, SvgStyleDefaults, svg_document_with_paints};

    let defaults = SvgStyleDefaults::from_properties([
        ("fill", "rgba(255, 0, 0, 0.5)"),
        ("fill-opacity", "0.8"),
        ("stroke", "blue"),
        ("stroke-opacity", "0.6"),
        ("stroke-width", "3"),
    ])
    .unwrap();
    let document = SvgDocument::parse_with_defaults(
        br#"<svg opacity="0.5"><path fill-rule="evenodd" fill-opacity="0.25"
             stroke-dasharray="2 2" d="M0 0H10V10H0Z M2 2H8V8H2Z"/></svg>"#,
        &defaults,
    )
    .unwrap();
    let family = svg_document_with_paints(&document, SvgPaintOverrides::default()).unwrap();
    let layers = family.children()[0].children();
    assert!((area(&layers[0]).abs() - 64.0).abs() < 1e-8);
    assert_eq!(
        layers[0].style().fill_color,
        Srgb::from_hex("#ff0000").unwrap()
    );
    assert_eq!(layers[0].style().fill_opacity, 0.0625);
    assert!(layers.len() > 2);
    for stroke in &layers[1..] {
        assert_eq!(
            stroke.style().stroke_color,
            Srgb::from_hex("#0000ff").unwrap()
        );
        assert_eq!(stroke.style().stroke_opacity, 0.3);
        assert_eq!(stroke.style().stroke_width, 3.0);
    }

    let overridden = svg_document_with_paints(
        &document,
        SvgPaintOverrides {
            fill_opacity: Some(0.9),
            stroke_opacity: Some(0.7),
            stroke_width: Some(5.0),
            ..Default::default()
        },
    )
    .unwrap();
    let layers = overridden.children()[0].children();
    assert_eq!(layers[0].style().fill_opacity, 0.9);
    for stroke in &layers[1..] {
        assert_eq!(stroke.style().stroke_opacity, 0.7);
        assert_eq!(stroke.style().stroke_width, 5.0);
    }
}

#[test]
fn sized_svg_refinement_keeps_inherited_defaults_in_every_document_parse() {
    use fmn_library::svg::{
        DEFAULT_SVG_SCENE_TOLERANCE, SvgDocument, SvgStyleDefaults, svg_document_for_size,
        svg_document_for_size_with_defaults, svg_document_for_size_with_tolerance_and_defaults,
    };
    let source = cubic_svg(16.0);
    let defaults = SvgStyleDefaults::from_properties([
        ("fill", "rgba(255, 0, 0, 0.5)"),
        ("fill-opacity", "0.4"),
        ("stroke", "blue"),
        ("stroke-opacity", "0.6"),
        ("stroke-width", "2"),
    ])
    .unwrap();
    let plain = SvgDocument::parse_with_defaults(source.as_bytes(), &defaults).unwrap();
    let sized =
        svg_document_for_size_with_defaults(source.as_bytes(), Some(4.0), None, &defaults).unwrap();
    assert!(sized.shapes[0].path.num_curves() > plain.shapes[0].path.num_curves());
    assert_eq!(sized.shapes[0].style, plain.shapes[0].style);
    assert_eq!(
        svg_document_for_size_with_defaults(source.as_bytes(), None, None, &defaults).unwrap(),
        plain,
    );
    let finer = svg_document_for_size_with_tolerance_and_defaults(
        source.as_bytes(),
        Some(4.0),
        None,
        DEFAULT_SVG_SCENE_TOLERANCE / 2.0,
        &defaults,
    )
    .unwrap();
    assert!(finer.shapes[0].path.num_curves() >= sized.shapes[0].path.num_curves());
    assert_eq!(finer.shapes[0].style, plain.shapes[0].style);
    assert_eq!(
        svg_document_for_size_with_defaults(
            source.as_bytes(),
            Some(4.0),
            None,
            &SvgStyleDefaults::default(),
        )
        .unwrap(),
        svg_document_for_size(source.as_bytes(), Some(4.0), None).unwrap(),
    );
}
