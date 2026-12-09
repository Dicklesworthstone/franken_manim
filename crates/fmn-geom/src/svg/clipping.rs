//! Same-document filled-vector clipping, lowered into editable native paths.
//!
//! A clipping definition contributes silhouettes, independently of its paint.
//! Each child is normalized using its own clip-rule before its filled set is
//! unioned with its siblings. Referenced definitions retain their document
//! stylesheet ancestry; neither host paint nor ancestor clipping is inherited.
//!
//! The first tier admits userSpaceOnUse. Object-bounding-box placement needs
//! unclipped, undecorated source bounds and is refused until that independent
//! geometry contract is available. Declared strokes are never approximated by
//! clipping their centerlines.

use super::*;

fn subject(el: &Element) -> CssSubject<'_> {
    CssSubject {
        tag: local_name(&el.name),
        id: attr(el, "id"),
        classes: attr(el, "class").unwrap_or(""),
    }
}

fn is_shape(name: &str) -> bool {
    matches!(
        name,
        "path" | "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon"
    )
}

fn is_description(name: &str) -> bool {
    matches!(name, "title" | "desc" | "metadata")
}

impl<'a, 'tree> Interpreter<'a, 'tree> {
    /// Replace the complete target scope with its clipped filled geometry.
    /// The caller has already drawn the target, descendants and markers, and
    /// reserved a separate curve-conversion allowance before doing so.
    pub(super) fn apply_clip(
        &mut self,
        id: &str,
        first_shape: usize,
        affine: Affine,
        _style: &Style,
        vp: Viewport,
        line: usize,
    ) -> Result<(), SvgError> {
        let clip = self.resolve_clip(id, affine, vp, line)?;
        if !clip.has_points() {
            // An empty clipping region removes every paint, including strokes.
            // This exact case needs no stroke-outline representation.
            let released = self.shapes[first_shape..]
                .iter()
                .map(|shape| shape.path.num_points())
                .sum();
            self.release_clip_points(released, line)?;
            self.shapes.truncate(first_shape);
            self.release_clip_points(clip.num_points(), line)?;
            return Ok(());
        }
        if self.shapes[first_shape..]
            .iter()
            .any(|shape| shape.style.stroke.is_some())
        {
            self.release_clip_points(clip.num_points(), line)?;
            return Err(unsupported(line, "clip-path stroke surfaces"));
        }
        let tolerance = self.clip_tolerance(line)?;
        let shape_count = self.shapes.len();
        for index in first_shape..shape_count {
            let rule = self.shapes[index].style.fill_rule;
            // Move, rather than clone, the retained geometry while the boolean
            // runs. Its point charge remains live until replacement succeeds.
            let source = std::mem::take(&mut self.shapes[index].path);
            let result = self.clip_boolean(
                &source,
                &clip,
                crate::BooleanOperation::Intersection,
                rule,
                FillRule::NonZero,
                tolerance,
                line,
            );
            match result {
                Ok(path) => {
                    self.release_clip_points(source.num_points(), line)?;
                    self.shapes[index].path = path;
                    self.shapes[index].kind = SvgShapeKind::Path;
                    self.shapes[index].style.fill_rule = FillRule::NonZero;
                }
                Err(error) => {
                    self.shapes[index].path = source;
                    self.release_clip_points(clip.num_points(), line)?;
                    return Err(error);
                }
            }
        }
        self.release_clip_points(clip.num_points(), line)?;

        // Stable, allocation-free removal of fully clipped shapes. Earlier
        // siblings are not scanned or changed when a nested scope completes.
        let mut write = first_shape;
        for read in first_shape..shape_count {
            if self.shapes[read].path.has_points() {
                self.shapes.swap(write, read);
                write += 1;
            }
        }
        self.shapes.truncate(write);
        Ok(())
    }

    fn clip_tolerance(&self, line: usize) -> Result<f64, SvgError> {
        let tolerance = 0.5 * self.tolerance;
        if !tolerance.is_finite() || tolerance <= 0.0 {
            return Err(malformed(line, "clip-path tolerance is not representable"));
        }
        Ok(tolerance)
    }

    fn clip_style(&mut self, id: &str, line: usize) -> Result<Style, SvgError> {
        let ancestry = self
            .reference_paths
            .get(id)
            .ok_or_else(|| malformed(line, "clipPath definition ancestry is missing"))?;
        self.css_work.charge(
            ancestry
                .len()
                .saturating_mul(std::mem::size_of::<&Element>()),
        )?;
        let ancestry = ancestry.clone();
        self.css_work
            .charge(self.definition_defaults.payload_work())?;
        let mut style = self.definition_defaults.clone();
        let mut path = Vec::new();
        for el in ancestry {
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
        // A definition remains referenceable even inside display:none. The
        // display of its actual graphics children is evaluated independently.
        style.display_none = false;
        style.opacity = 1.0;
        style.local_opacity = 1.0;
        Ok(style)
    }

    /// Check the clipPath content model before entering ordinary geometry
    /// traversal. A direct use of a shape is admitted; groups or indirect use
    /// chains are not valid clipPath children, even though ordinary SVG use
    /// expansion supports both elsewhere in the document.
    fn validate_clip_children(&self, definition: &Element) -> Result<(), SvgError> {
        for child in &definition.children {
            let name = local_name(&child.name);
            if is_description(name) {
                continue;
            }
            let shape = if name == "use" {
                self.check_refusals(child)?;
                let href = attr(child, "href")
                    .ok_or_else(|| malformed(child.line, "use element without `href`"))?;
                let id = href
                    .trim()
                    .strip_prefix('#')
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| malformed(child.line, "use href is not a nonempty fragment"))?;
                let target =
                    self.ids
                        .get(id)
                        .copied()
                        .ok_or_else(|| SvgError::MissingReference {
                            line: child.line,
                            id: id.to_owned(),
                        })?;
                if !is_shape(local_name(&target.name)) {
                    return Err(unsupported(child.line, "clipPath indirect use"));
                }
                if child
                    .children
                    .iter()
                    .any(|el| !is_description(local_name(&el.name)))
                {
                    return Err(unsupported(child.line, "clipPath use children"));
                }
                target
            } else if is_shape(name) {
                child
            } else {
                return Err(unsupported(child.line, &format!("clipPath child {name}")));
            };
            if let Some(child) = shape
                .children
                .iter()
                .find(|el| !is_description(local_name(&el.name)))
            {
                return Err(unsupported(
                    child.line,
                    &format!("clipPath shape child {}", local_name(&child.name)),
                ));
            }
        }
        Ok(())
    }

    /// Return one normalized filled set, with its output points still charged.
    fn resolve_clip(
        &mut self,
        id: &str,
        affine: Affine,
        vp: Viewport,
        line: usize,
    ) -> Result<QuadPath, SvgError> {
        self.css_work.charge(id.len().saturating_add(1))?;
        let target = self
            .ids
            .get(id)
            .copied()
            .ok_or_else(|| SvgError::MissingReference {
                line,
                id: id.to_owned(),
            })?;
        if local_name(&target.name) != "clipPath" {
            return Err(malformed(
                line,
                format!("url(#{id}) does not name a clipPath"),
            ));
        }
        if self.use_stack.iter().any(|open| open == id) {
            return Err(SvgError::Cycle { id: id.to_owned() });
        }
        self.admit_reference()?;
        match attr(target, "clipPathUnits")
            .unwrap_or("userSpaceOnUse")
            .trim()
        {
            "userSpaceOnUse" => {}
            "objectBoundingBox" => {
                return Err(unsupported(target.line, "clipPath objectBoundingBox units"));
            }
            _ => {
                return Err(malformed(
                    target.line,
                    "clipPathUnits must be userSpaceOnUse or objectBoundingBox",
                ));
            }
        }
        self.validate_clip_children(target)?;
        let style = self.clip_style(id, target.line)?;
        let placed = match attr(target, "transform") {
            Some(value) => affine.then(parse_transform(value, target.line)?),
            None => affine,
        };
        let depth = self.render_depth.saturating_add(1);
        if depth > self.limits.max_depth {
            return Err(SvgError::TooDeep {
                depth,
                limit: self.limits.max_depth,
            });
        }
        let definition_path = if self.stylesheet.rules.is_empty() {
            Vec::new()
        } else {
            self.reference_paths
                .get(id)
                .ok_or_else(|| malformed(line, "clipPath definition ancestry is missing"))?
                .iter()
                .map(|el| subject(el))
                .collect()
        };
        let old_path = std::mem::replace(&mut self.css_path, definition_path);
        let old_scope = std::mem::replace(&mut self.css_scope, 0);
        let old_points = self.points;
        self.render_depth = depth;
        self.use_stack.push(id.to_owned());
        let result = self.resolve_clip_contents(target, placed, &style, vp);
        self.use_stack.pop();
        self.render_depth -= 1;
        self.css_scope = old_scope;
        self.css_path = old_path;
        if result.is_err() {
            // All captured/Boolean temporaries have been dropped. The parent
            // shape stream survives capture unchanged; only live storage is
            // released here, never any consumed work or expansion budget.
            self.points = old_points;
        }
        result
    }

    fn resolve_clip_contents(
        &mut self,
        target: &'tree Element,
        placed: Affine,
        style: &Style,
        vp: Viewport,
    ) -> Result<QuadPath, SvgError> {
        let line = target.line;
        let tolerance = self.clip_tolerance(line)?;
        let old_tolerance = std::mem::replace(&mut self.tolerance, tolerance);
        let result = self.capture_children(target, placed, style, vp, CollectionMode::Clip);
        self.tolerance = old_tolerance;
        let shapes = result?;
        let mut union = QuadPath::new();
        for shape in shapes {
            let next = self.clip_boolean(
                &union,
                &shape.path,
                crate::BooleanOperation::Union,
                FillRule::NonZero,
                shape.style.fill_rule,
                tolerance,
                line,
            )?;
            self.release_clip_points(union.num_points(), line)?;
            self.release_clip_points(shape.path.num_points(), line)?;
            union = next;
        }
        if let Some(id) = style.clip_path.as_deref() {
            let clip = self.resolve_clip(id, placed, vp, line)?;
            let intersection = self.clip_boolean(
                &union,
                &clip,
                crate::BooleanOperation::Intersection,
                FillRule::NonZero,
                FillRule::NonZero,
                tolerance,
                line,
            )?;
            self.release_clip_points(union.num_points(), line)?;
            self.release_clip_points(clip.num_points(), line)?;
            union = intersection;
        }
        Ok(union)
    }

    fn release_clip_points(&mut self, points: usize, line: usize) -> Result<(), SvgError> {
        self.points = self
            .points
            .checked_sub(points)
            .ok_or_else(|| malformed(line, "clip-path point accounting mismatch"))?;
        Ok(())
    }

    /// One bounded Boolean operation. Inputs remain charged until the caller
    /// releases them; the returned geometry carries a new live point charge.
    #[allow(clippy::too_many_arguments)]
    fn clip_boolean(
        &mut self,
        subject: &QuadPath,
        clip: &QuadPath,
        operation: crate::BooleanOperation,
        subject_fill_rule: FillRule,
        clip_fill_rule: FillRule,
        tolerance: f64,
        line: usize,
    ) -> Result<QuadPath, SvgError> {
        let available = self.limits.max_output_points.saturating_sub(self.points);
        let mut limits = self.clip_remaining;
        // Closed polygon contours use fewer than four point records per
        // output edge, including their subpath breaks. Cap before allocation,
        // then account for the actual records returned by the kernel.
        limits.max_output_segments = limits.max_output_segments.min(available / 4);
        let result = crate::path_boolean_flattened(
            subject,
            clip,
            operation,
            crate::BooleanOptions {
                tolerance,
                subject_fill_rule,
                clip_fill_rule,
                limits,
            },
        )
        .map_err(|source| SvgError::Clip { line, source })?;
        let used = result.stats;
        let remaining = &mut self.clip_remaining;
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
        self.points = self
            .points
            .checked_add(result.path.num_points())
            .filter(|&count| count <= self.limits.max_output_points)
            .ok_or(SvgError::TooManyPoints {
                limit: self.limits.max_output_points,
            })?;
        Ok(result.path)
    }
}
