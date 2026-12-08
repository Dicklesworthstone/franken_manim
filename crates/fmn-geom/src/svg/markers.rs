//! SVG marker instances lowered into the ordinary, bounded shape stream.
//!
//! Marker vertices come from the authored command stream in `marker_path`,
//! never from the quadratic converter's refinement points. Definition styles
//! use their original document ancestry; only context paints and the host's
//! opacity cross the instance boundary.

use super::*;

#[derive(Clone, Copy)]
pub(super) struct ContextPaints {
    pub(super) fill: (Option<Paint>, f64),
    pub(super) stroke: (Option<Paint>, f64),
}

/// Index only marker ancestry. The XML element and depth limits bound both
/// traversal and retained ancestor references; duplicate IDs follow `ids`.
pub(super) fn collect_paths<'tree>(
    root: &'tree Element,
    ids: &HashMap<String, &'tree Element>,
) -> HashMap<&'tree str, Vec<&'tree Element>> {
    fn visit<'tree>(
        el: &'tree Element,
        ids: &HashMap<String, &'tree Element>,
        path: &mut Vec<&'tree Element>,
        out: &mut HashMap<&'tree str, Vec<&'tree Element>>,
    ) {
        path.push(el);
        if local_name(&el.name) == "marker"
            && let Some(id) = attr(el, "id")
            && ids.get(id).is_some_and(|target| std::ptr::eq(*target, el))
        {
            out.insert(id, path.clone());
        }
        for child in &el.children {
            visit(child, ids, path, out);
        }
        path.pop();
    }
    let mut result = HashMap::new();
    visit(root, ids, &mut Vec::new(), &mut result);
    result
}

/// A marker property accepts only `none` or one same-document URL. Reuse the
/// paint URL grammar, including its external-reference refusal.
pub(super) fn parse_reference(value: &str, line: usize) -> Result<Option<String>, SvgError> {
    match parse_paint(value, line)? {
        Some((PaintInput::None, _)) => Ok(None),
        Some((PaintInput::Url(id), _)) => Ok(Some(id)),
        _ => Err(malformed(line, "marker reference must be none or url(#id)")),
    }
}

fn subject(el: &Element) -> CssSubject<'_> {
    CssSubject {
        tag: local_name(&el.name),
        id: attr(el, "id"),
        classes: attr(el, "class").unwrap_or(""),
    }
}

fn orient(value: Option<&str>, site: &MarkerSite, line: usize) -> Result<f64, SvgError> {
    let value = value.unwrap_or("0").trim();
    if matches!(value, "auto" | "auto-start-reverse") {
        let reverse = value == "auto-start-reverse" && site.kind == MarkerPosition::Start;
        return Ok(site.angle.to_degrees() + if reverse { 180.0 } else { 0.0 });
    }
    let (number, scale) = if let Some(number) = value.strip_suffix("deg") {
        (number, 1.0)
    } else if let Some(number) = value.strip_suffix("grad") {
        (number, 0.9)
    } else if let Some(number) = value.strip_suffix("rad") {
        (number, 180.0 / std::f64::consts::PI)
    } else if let Some(number) = value.strip_suffix("turn") {
        (number, 360.0)
    } else {
        (value, 1.0)
    };
    let angle = parse_number(number, line, "marker orient")? * scale;
    if !angle.is_finite() {
        return Err(SvgError::NonFinite {
            line,
            context: "marker orient",
        });
    }
    // Reduce before trigonometry, including very large finite authored angles.
    Ok(angle % 360.0)
}

impl<'a, 'tree> Interpreter<'a, 'tree> {
    /// Both use and marker instances spend the same expansion and recursion
    /// budgets. A long acyclic reference chain must not overflow the Rust stack.
    pub(super) fn admit_reference(&mut self) -> Result<(), SvgError> {
        let depth = self.use_stack.len().saturating_add(1);
        if depth > self.limits.max_depth {
            return Err(SvgError::TooDeep {
                depth,
                limit: self.limits.max_depth,
            });
        }
        self.expansions = self
            .expansions
            .checked_add(1)
            .filter(|&count| count <= self.limits.max_use_expansions)
            .ok_or(SvgError::TooManyUseExpansions {
                limit: self.limits.max_use_expansions,
            })?;
        Ok(())
    }

    fn marker_style(&mut self, id: &str) -> Result<Style, SvgError> {
        if let Some(style) = self.marker_styles.get(id) {
            self.css_work.charge(style.payload_work())?;
            return Ok(style.clone());
        }
        let ancestry = self
            .marker_paths
            .get(id)
            .ok_or_else(|| malformed(1, "marker definition ancestry is missing"))?;
        let mut style = self.definition_defaults.clone();
        let mut path = Vec::new();
        for &el in ancestry {
            self.check_refusals(el)?;
            self.css_work
                .charge(el.attrs.iter().fold(1usize, |cost, (name, value)| {
                    cost.saturating_add(name.len()).saturating_add(value.len())
                }))?;
            if !self.stylesheet.rules.is_empty() {
                path.push(subject(el));
            }
            style.cascade(el, &self.stylesheet, &path, &mut self.css_work)?;
        }
        // Ancestor opacity is not an inherited property. The referenced marker
        // carries its own computed opacity, independently of its DOM location.
        style.opacity = style.local_opacity;
        style.display_none = false;
        self.css_work.charge(style.payload_work())?;
        self.marker_styles.insert(id.to_owned(), style.clone());
        Ok(style)
    }

    pub(super) fn paint_alpha(&self, paint: &PaintInput, color_alpha: f64) -> f64 {
        match paint {
            PaintInput::Color(_, alpha) => *alpha,
            PaintInput::CurrentColor => color_alpha,
            PaintInput::ContextFill => self.context_paints.map_or(1.0, |context| context.fill.1),
            PaintInput::ContextStroke => {
                self.context_paints.map_or(1.0, |context| context.stroke.1)
            }
            _ => 1.0,
        }
    }

    pub(super) fn render_markers(
        &mut self,
        sites: &[MarkerSite],
        affine: Affine,
        host: &Style,
        vp: Viewport,
        line: usize,
    ) -> Result<(), SvgError> {
        for site in sites {
            let index = match site.kind {
                MarkerPosition::Start => 0,
                MarkerPosition::Mid => 1,
                MarkerPosition::End => 2,
            };
            if let Some(id) = host.markers[index].as_deref() {
                self.render_marker(id, site, affine, host, vp, line)?;
            }
        }
        Ok(())
    }

    fn render_marker(
        &mut self,
        id: &str,
        site: &MarkerSite,
        affine: Affine,
        host: &Style,
        vp: Viewport,
        line: usize,
    ) -> Result<(), SvgError> {
        self.css_work.charge(id.len().saturating_add(1))?;
        let target = self
            .ids
            .get(id)
            .copied()
            .ok_or_else(|| SvgError::MissingReference {
                line,
                id: id.to_owned(),
            })?;
        if local_name(&target.name) != "marker" {
            return Err(malformed(
                line,
                format!("url(#{id}) does not name a marker"),
            ));
        }
        if self.use_stack.iter().any(|open| open == id) {
            return Err(SvgError::Cycle { id: id.to_owned() });
        }
        self.admit_reference()?;
        let line = target.line;
        let mut style = self.marker_style(id)?;
        let size = Viewport {
            width: opt_length(target, "markerWidth", vp, Viewport::x, line)?.unwrap_or(3.0),
            height: opt_length(target, "markerHeight", vp, Viewport::y, line)?.unwrap_or(3.0),
        };
        if !size.width.is_finite() || !size.height.is_finite() {
            return Err(SvgError::NonFinite {
                line,
                context: "marker viewport",
            });
        }
        if size.width < 0.0 || size.height < 0.0 {
            return Err(malformed(line, "marker dimensions must be non-negative"));
        }
        let units = match attr(target, "markerUnits").unwrap_or("strokeWidth").trim() {
            "strokeWidth" => vp.other(host.stroke_width),
            "userSpaceOnUse" => 1.0,
            _ => {
                return Err(malformed(
                    line,
                    "markerUnits must be strokeWidth or userSpaceOnUse",
                ));
            }
        };
        if !units.is_finite() {
            return Err(SvgError::NonFinite {
                line,
                context: "marker stroke width",
            });
        }
        let angle = orient(attr(target, "orient"), site, line)?;
        if size.width == 0.0 || size.height == 0.0 || units == 0.0 {
            return Ok(());
        }
        let view_box = parse_viewbox(attr(target, "viewBox"), line)?;
        let map = viewbox_affine(view_box, size, attr(target, "preserveAspectRatio"), line)?;
        let user_space = size.user_space(view_box);
        let rx = symbol_anchor(target, "refX", user_space.width)?.unwrap_or(0.0);
        let ry = symbol_anchor(target, "refY", user_space.height)?.unwrap_or(0.0);
        let (rx, ry) = map.apply(rx, ry);
        let placed = affine
            .then(Affine::translate(site.position[0], site.position[1]))
            .then(Affine::rotate(angle))
            .then(Affine::scale(units, units))
            .then(Affine::translate(-rx, -ry));
        let local_tolerance = placed.local_tolerance(self.tolerance, line)?;
        // Curve conversion and viewport clipping are separate approximations.
        // Split their allowance before either runs; placement has already
        // reserved its own affine-rounding share in local_tolerance().
        let source_tolerance = if style.overflow_hidden {
            0.5 * local_tolerance
        } else {
            local_tolerance
        };
        if source_tolerance == 0.0 {
            return Err(geom(GeomError::ToleranceUnreachable { needed: usize::MAX }));
        }
        let contents = match attr(target, "transform") {
            Some(transform) => map.then(parse_transform(transform, line)?),
            None => map,
        };
        let context = ContextPaints {
            fill: (
                self.resolve_paint(&host.fill, host.color, line)?,
                self.paint_alpha(&host.fill, host.color_alpha),
            ),
            stroke: (
                self.resolve_paint(&host.stroke, host.color, line)?,
                self.paint_alpha(&host.stroke, host.color_alpha),
            ),
        };
        style.opacity *= host.opacity;

        // Marker definitions enter through render_children rather than
        // render_element, so count the definition itself in the expanded stack.
        let depth = self.render_depth.saturating_add(1);
        if depth > self.limits.max_depth {
            return Err(SvgError::TooDeep {
                depth,
                limit: self.limits.max_depth,
            });
        }

        // Render in the marker's viewport first so hidden overflow can be
        // checked before placing it in world coordinates. Nested instances use
        // these same scopes and budgets, restoring the caller on every error.
        let definition_path = if self.stylesheet.rules.is_empty() {
            Vec::new()
        } else {
            self.marker_paths
                .get(id)
                .ok_or_else(|| malformed(line, "marker definition ancestry is missing"))?
                .iter()
                .map(|el| subject(el))
                .collect()
        };
        let old_path = std::mem::replace(&mut self.css_path, definition_path);
        let old_scope = std::mem::replace(&mut self.css_scope, 0);
        let old_context = self.context_paints.replace(context);
        let old_tolerance = std::mem::replace(&mut self.tolerance, source_tolerance);
        let first_shape = self.shapes.len();
        self.use_stack.push(id.to_owned());
        self.render_depth = depth;
        let result = self.render_children(target, contents, &style, user_space);
        self.render_depth -= 1;
        self.use_stack.pop();
        self.css_path = old_path;
        self.css_scope = old_scope;
        self.context_paints = old_context;
        self.tolerance = old_tolerance;
        result?;

        let shapes = self.shapes.split_off(first_shape);
        for mut shape in shapes {
            // Source geometry has already spent the input/output budgets.
            // Release this shape before reserving its final clipped topology.
            self.points = self
                .points
                .checked_sub(shape.path.num_points())
                .ok_or_else(|| malformed(line, "marker point accounting mismatch"))?;
            if style.overflow_hidden && !contained(&shape, size) {
                self.clip_marker(&mut shape, size, 0.5 * local_tolerance, line)?;
            }
            self.css_work.charge(
                shape
                    .style
                    .stroke_dasharray
                    .len()
                    .saturating_mul(std::mem::size_of::<Length>()),
            )?;
            let resolved = resolved_style(&shape.style);
            self.emit(shape.path, shape.kind, placed, &resolved, size, line)?;
        }
        Ok(())
    }

    fn clip_marker(
        &mut self,
        shape: &mut SvgShape,
        size: Viewport,
        tolerance: f64,
        line: usize,
    ) -> Result<(), SvgError> {
        // A painted stroke must be clipped as a surface, not as a centerline.
        // Keep the precise refusal, including initially invisible stroke roles.
        if shape.style.stroke.is_some() {
            return Err(unsupported(line, "marker overflow clipping"));
        }
        let viewport = rect_path(0.0, 0.0, size.width, size.height, 0.0, 0.0)?;
        // Use the single bounded flattening route. A routed boolean can first
        // try and decline a curve-preserving probe whose work is not included
        // in the fallback's statistics; that would undercount this shared cap.
        let result = crate::path_boolean_flattened(
            &shape.path,
            &viewport,
            crate::BooleanOperation::Intersection,
            crate::BooleanOptions {
                tolerance,
                subject_fill_rule: shape.style.fill_rule,
                clip_fill_rule: FillRule::NonZero,
                limits: self.marker_clip_remaining,
            },
        )
        .map_err(|source| SvgError::MarkerClip { line, source })?;
        let used = result.stats;
        let remaining = &mut self.marker_clip_remaining;
        remaining.max_flattened_segments = remaining
            .max_flattened_segments
            .saturating_sub(used.flattened_segments);
        remaining.max_pair_tests = remaining.max_pair_tests.saturating_sub(used.pair_tests);
        remaining.max_intersections = remaining
            .max_intersections
            .saturating_sub(used.intersections);
        remaining.max_classification_tests = remaining
            .max_classification_tests
            .saturating_sub(used.classification_tests);
        remaining.max_output_segments = remaining
            .max_output_segments
            .saturating_sub(used.output_segments);
        // Boolean boundaries are consistently oriented filled sets. They need
        // neither the original even-odd rule nor a basic-shape constructor tag.
        shape.path = result.path;
        shape.style.fill_rule = FillRule::NonZero;
        shape.kind = SvgShapeKind::Path;
        Ok(())
    }
}

/// Avoid a boolean when no clipping is required. Control-hull bounds
/// are conservative for quadratics, and a miter/cap expansion bounds the stroke.
/// A caller can request visible overflow explicitly; we never cut centerlines
/// and pretend their new caps are a correctly clipped painted stroke.
fn contained(shape: &SvgShape, size: Viewport) -> bool {
    let style = &shape.style;
    let stroke = if style.stroke.is_some() {
        let join = if style.line_join == LineJoin::Miter {
            style.miter_limit.max(1.0)
        } else {
            1.0
        };
        let cap = if style.line_cap == LineCap::Square {
            std::f64::consts::SQRT_2
        } else {
            1.0
        };
        0.5 * style.stroke_width * join.max(cap)
    } else {
        0.0
    };
    // Invisible paint roles stay editable after import, so their geometry must
    // meet the same admission rather than becoming an un-clipped latent shape.
    shape.path.points().iter().all(|point| {
        point[0] - stroke >= 0.0
            && point[0] + stroke <= size.width
            && point[1] - stroke >= 0.0
            && point[1] + stroke <= size.height
    })
}

/// Re-enter the sole geometry/width emitter with already-resolved paint values.
fn resolved_style(source: &SvgStyle) -> Style {
    let paint = |source: Option<Paint>| match source {
        Some(Paint::Color(color)) => PaintInput::Color(color, 1.0),
        None => PaintInput::None,
    };
    Style {
        fill: paint(source.fill),
        fill_opacity: source.fill_opacity,
        fill_rule: source.fill_rule,
        stroke: paint(source.stroke),
        stroke_width: Length::User(source.stroke_width),
        stroke_opacity: source.stroke_opacity,
        line_cap: source.line_cap,
        line_join: source.line_join,
        miter_limit: source.miter_limit,
        dash: source
            .stroke_dasharray
            .iter()
            .copied()
            .map(Length::User)
            .collect(),
        dash_offset: Length::User(source.stroke_dashoffset),
        opacity: source.opacity,
        ..Style::default()
    }
}
