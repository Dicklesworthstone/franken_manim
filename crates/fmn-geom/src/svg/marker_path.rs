//! Authored SVG vertices and endpoint tangents, independent of curve refinement.
//!
//! SVG 2 §§9.4 and 13.7 orient markers from authored segments. A cubic or
//! elliptical arc may become many quadratics without introducing new markers.
//! Degenerate directions are resolved in two linear passes per subpath. The
//! search deliberately stays within that subpath, as required by SVG 1.1
//! Appendix F.5: unrelated subpaths do not supply a zero-length path's tangent.

use crate::scalar;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MarkerPosition {
    Start,
    Mid,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct MarkerSite {
    pub(super) position: [f64; 2],
    /// Radians in the shape's local user coordinate system.
    pub(super) angle: f64,
    pub(super) kind: MarkerPosition,
}

type Direction = [f64; 2];

#[derive(Clone, Copy)]
struct Vertex {
    position: [f64; 2],
    incoming: Option<usize>,
    outgoing: Option<usize>,
}

struct Segment {
    start: Option<Direction>,
    end: Option<Direction>,
}

struct Subpath {
    first: usize,
    last: usize,
    segments: std::ops::Range<usize>,
    closed: bool,
}

#[derive(Default)]
pub(super) struct MarkerPath {
    vertices: Vec<Vertex>,
    segments: Vec<Segment>,
    subpaths: Vec<Subpath>,
    /// First vertex and first segment of the current open subpath.
    active: Option<(usize, usize)>,
}

/// Normalize before squaring, including directions near either f64 extreme.
fn unit([x, y]: Direction) -> Option<Direction> {
    let scale = x.abs().max(y.abs());
    if scale == 0.0 || !scale.is_finite() {
        return None;
    }
    let (x, y) = (x / scale, y / scale);
    let length = (x * x + y * y).sqrt();
    Some([x / length, y / length])
}

fn direction(from: [f64; 2], to: [f64; 2]) -> Option<Direction> {
    let delta = [to[0] - from[0], to[1] - from[1]];
    if delta.iter().all(|value| value.is_finite()) {
        unit(delta)
    } else {
        // A finite authored chord can overflow while subtracting endpoints.
        unit([0.5 * to[0] - 0.5 * from[0], 0.5 * to[1] - 0.5 * from[1]])
    }
}

fn angle(incoming: Option<Direction>, outgoing: Option<Direction>) -> f64 {
    let vector = match (incoming, outgoing) {
        (Some(a), Some(b)) => {
            let sum = [a[0] + b[0], a[1] + b[1]];
            // The W3C marker draft specifies the incoming direction when
            // exact antiparallel unit vectors have no unique bisector.
            if sum == [0.0, 0.0] { a } else { sum }
        }
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => [1.0, 0.0],
    };
    scalar::atan2(vector[1], vector[0])
}

impl MarkerPath {
    pub(super) fn move_to(&mut self, position: [f64; 2]) {
        self.finish_subpath(false);
        self.vertices.push(Vertex {
            position,
            incoming: None,
            outgoing: None,
        });
        self.active = Some((self.vertices.len() - 1, self.segments.len()));
    }

    fn begin_segment(&mut self) -> usize {
        if self.vertices.is_empty() {
            self.move_to([0.0, 0.0]);
        }
        let current = self.vertices.len() - 1;
        // Drawing immediately after Z begins at its existing final vertex;
        // there was no authored moveto, so do not invent an extra marker.
        self.active.get_or_insert((current, self.segments.len()));
        current
    }

    pub(super) fn segment_to(
        &mut self,
        position: [f64; 2],
        start: Option<Direction>,
        end: Option<Direction>,
    ) {
        let current = self.begin_segment();
        let index = self.segments.len();
        self.segments.push(Segment { start, end });
        self.vertices[current].outgoing = Some(index);
        self.vertices.push(Vertex {
            position,
            incoming: Some(index),
            outgoing: None,
        });
    }

    pub(super) fn line_to(&mut self, position: [f64; 2]) {
        let current = self.begin_segment();
        let tangent = direction(self.vertices[current].position, position);
        self.segment_to(position, tangent, tangent);
    }

    pub(super) fn quad_to(&mut self, handle: [f64; 2], position: [f64; 2]) {
        let current = self.begin_segment();
        let from = self.vertices[current].position;
        let chord = direction(from, position);
        let start = direction(from, handle).or(chord);
        let end = direction(handle, position).or(chord);
        self.segment_to(position, start, end);
    }

    pub(super) fn cubic_to(&mut self, h1: [f64; 2], h2: [f64; 2], position: [f64; 2]) {
        let current = self.begin_segment();
        let from = self.vertices[current].position;
        let start = [h1, h2, position]
            .into_iter()
            .find_map(|point| direction(from, point));
        let end = [h2, h1, from]
            .into_iter()
            .find_map(|point| direction(point, position));
        self.segment_to(position, start, end);
    }

    pub(super) fn close(&mut self) {
        self.begin_segment();
        if let Some((first, _)) = self.active {
            self.line_to(self.vertices[first].position);
            self.finish_subpath(true);
        }
    }

    /// Basic-shape equivalent paths omit an ineffective closing command.
    fn close_equivalent(&mut self) {
        self.begin_segment();
        if let Some((first, _)) = self.active {
            if self.vertices[first].position != self.vertices[self.vertices.len() - 1].position {
                self.line_to(self.vertices[first].position);
            }
            self.finish_subpath(true);
        }
    }

    fn finish_subpath(&mut self, closed: bool) {
        if let Some((first, segment_start)) = self.active.take() {
            self.subpaths.push(Subpath {
                first,
                last: self.vertices.len() - 1,
                segments: segment_start..self.segments.len(),
                closed,
            });
        }
    }

    pub(super) fn finish(mut self) -> Vec<MarkerSite> {
        self.finish_subpath(false);
        for subpath in &self.subpaths {
            let segments = &mut self.segments[subpath.segments.clone()];
            let first = segments.iter().find_map(|segment| segment.start);
            let last = segments.iter().rev().find_map(|segment| segment.end);
            let mut preceding = None;
            for segment in segments.iter_mut() {
                let own_end = segment.end;
                segment.start = segment.start.or(preceding).or(first).or(Some([1.0, 0.0]));
                preceding = own_end.or(preceding);
            }
            let mut following = None;
            for segment in segments.iter_mut().rev() {
                let own_end = segment.end;
                // A zero segment's resolved start may look backward. Its
                // end must look forward to the next *nonzero* segment.
                segment.end = own_end.or(following).or(last).or(Some([1.0, 0.0]));
                if own_end.is_some() {
                    following = segment.start;
                }
            }
        }
        for subpath in &self.subpaths {
            if subpath.closed && subpath.first != subpath.last {
                let incoming = self.vertices[subpath.last].incoming;
                // A continuation after Z supplies the outgoing segment;
                // otherwise the closed subpath wraps to its first segment.
                let outgoing = self.vertices[subpath.last]
                    .outgoing
                    .or(self.vertices[subpath.first].outgoing);
                // The initial vertex still follows its own first segment.
                // When it is shared with an earlier Z, keep that incoming
                // segment too: no moveto introduced a separate vertex here.
                self.vertices[subpath.first].incoming =
                    self.vertices[subpath.first].incoming.or(incoming);
                self.vertices[subpath.last].outgoing = outgoing;
            }
        }
        let mut sites = Vec::with_capacity(self.vertices.len().max(2));
        for (index, vertex) in self.vertices.iter().enumerate() {
            let incoming = vertex.incoming.and_then(|i| self.segments[i].end);
            let outgoing = vertex.outgoing.and_then(|i| self.segments[i].start);
            let kind = if index == 0 {
                MarkerPosition::Start
            } else if index + 1 == self.vertices.len() {
                MarkerPosition::End
            } else {
                MarkerPosition::Mid
            };
            sites.push(MarkerSite {
                position: vertex.position,
                angle: angle(incoming, outgoing),
                kind,
            });
        }
        if sites.len() == 1 {
            sites.push(MarkerSite {
                kind: MarkerPosition::End,
                ..sites[0]
            });
        }
        sites
    }
}

pub(super) fn marker_sites_for_polyline(points: &[[f64; 2]], closed: bool) -> Vec<MarkerSite> {
    let Some((&first, rest)) = points.split_first() else {
        return Vec::new();
    };
    let mut path = MarkerPath::default();
    path.move_to(first);
    for &point in rest {
        path.line_to(point);
    }
    if closed {
        path.close_equivalent();
    }
    path.finish()
}

pub(super) fn marker_sites_for_ellipse(cx: f64, cy: f64, rx: f64, ry: f64) -> Vec<MarkerSite> {
    let mut path = MarkerPath::default();
    path.move_to([cx + rx, cy]);
    for (position, start, end) in [
        ([cx, cy + ry], [0.0, 1.0], [-1.0, 0.0]),
        ([cx - rx, cy], [-1.0, 0.0], [0.0, -1.0]),
        ([cx, cy - ry], [0.0, -1.0], [1.0, 0.0]),
        ([cx + rx, cy], [1.0, 0.0], [0.0, 1.0]),
    ] {
        path.segment_to(position, Some(start), Some(end));
    }
    path.close_equivalent();
    path.finish()
}

pub(super) fn marker_sites_for_rect(
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    rx: f64,
    ry: f64,
) -> Vec<MarkerSite> {
    if rx <= 0.0 || ry <= 0.0 {
        return marker_sites_for_polyline(
            &[
                [x, y],
                [x + width, y],
                [x + width, y + height],
                [x, y + height],
            ],
            true,
        );
    }
    let (rx, ry) = (rx.min(width / 2.0), ry.min(height / 2.0));
    let mut path = MarkerPath::default();
    path.move_to([x + rx, y]);
    for (line_end, arc_end, start, end) in [
        (
            [x + width - rx, y],
            [x + width, y + ry],
            [1.0, 0.0],
            [0.0, 1.0],
        ),
        (
            [x + width, y + height - ry],
            [x + width - rx, y + height],
            [0.0, 1.0],
            [-1.0, 0.0],
        ),
        (
            [x + rx, y + height],
            [x, y + height - ry],
            [-1.0, 0.0],
            [0.0, -1.0],
        ),
        ([x, y + ry], [x + rx, y], [0.0, -1.0], [1.0, 0.0]),
    ] {
        path.line_to(line_end);
        path.segment_to(arc_end, Some(start), Some(end));
    }
    path.close_equivalent();
    path.finish()
}

#[cfg(test)]
mod tests {
    use super::super::{SvgError, parse_path_data_with_markers};
    use super::*;
    use std::f64::consts::{FRAC_PI_2, FRAC_PI_4, PI};

    fn parsed(source: &str) -> Result<Vec<MarkerSite>, SvgError> {
        let (_, sites) = parse_path_data_with_markers(source, 1, &mut 0, 4096, 0.001, 65536)?;
        Ok(sites)
    }

    fn angle_near(actual: f64, expected: f64) {
        assert!(scalar::sin(actual - expected).abs() < 1e-12);
        assert!(scalar::cos(actual - expected) > 0.999999999999);
    }

    #[test]
    fn cubic_refinement_preserves_authored_sites_and_exact_tangents() -> Result<(), SvgError> {
        let sites = parsed("M0 0 C0 10 10 10 10 0 L20 0")?;
        assert_eq!(sites.len(), 3);
        assert_eq!(sites[1].position, [10.0, 0.0]);
        angle_near(sites[0].angle, FRAC_PI_2);
        angle_near(sites[1].angle, -FRAC_PI_4);
        angle_near(sites[2].angle, 0.0);
        let degenerate = parsed("M0 0 C0 0 10 10 10 10")?;
        angle_near(degenerate[0].angle, FRAC_PI_4);
        angle_near(degenerate[1].angle, FRAC_PI_4);
        Ok(())
    }

    #[test]
    fn arcs_have_one_segment_and_tangents_do_not_depend_on_refinement() -> Result<(), SvgError> {
        let source = "M10 0 A10 10 0 0 1 0 10";
        let (coarse, a) = parse_path_data_with_markers(source, 1, &mut 0, 4096, 0.1, 65536)?;
        let (fine, b) = parse_path_data_with_markers(source, 1, &mut 0, 4096, 0.0001, 65536)?;
        assert!(fine.num_points() > coarse.num_points());
        assert_eq!(a, b);
        assert_eq!(a.len(), 2);
        angle_near(a[0].angle, FRAC_PI_2);
        angle_near(a[1].angle, PI);
        let omitted = parsed("M0 0 A10 10 0 0 1 0 0 L10 0")?;
        assert_eq!(omitted.len(), 2);
        let line = parsed("M0 0 A0 10 45 1 0 10 10")?;
        angle_near(line[0].angle, FRAC_PI_4);
        Ok(())
    }

    #[test]
    fn zero_segments_resolve_incoming_and_outgoing_independently() {
        let sites = marker_sites_for_polyline(
            &[[0.0, 0.0], [1.0, 0.0], [1.0, 0.0], [1.0, 0.0], [1.0, 1.0]],
            false,
        );
        angle_near(sites[1].angle, 0.0);
        angle_near(sites[2].angle, FRAC_PI_4);
        angle_near(sites[3].angle, FRAC_PI_2);
        let zero = marker_sites_for_polyline(&[[2.0, 3.0]; 3], false);
        assert_eq!(zero.len(), 3);
        assert!(zero.iter().all(|site| site.angle == 0.0));
    }

    #[test]
    fn move_vertices_are_kept_but_start_and_end_belong_to_the_whole_path() -> Result<(), SvgError> {
        let sites = parsed("M0 0 L1 0 M2 0 M3 0 L3 1")?;
        assert_eq!(sites.len(), 5);
        assert_eq!(sites[0].kind, MarkerPosition::Start);
        assert_eq!(sites[4].kind, MarkerPosition::End);
        assert!(
            sites[1..4]
                .iter()
                .all(|site| site.kind == MarkerPosition::Mid)
        );
        angle_near(sites[3].angle, FRAC_PI_2);
        let single = parsed("M7 9")?;
        assert_eq!(single.len(), 2);
        assert_eq!(single[0].kind, MarkerPosition::Start);
        assert_eq!(single[1].kind, MarkerPosition::End);
        Ok(())
    }

    #[test]
    fn closed_seams_bisect_and_closing_commands_are_authored_vertices() -> Result<(), SvgError> {
        let sites = parsed("M0 0 L10 0 L10 10 Z M20 0 L30 0 Z")?;
        assert_eq!(sites.len(), 7);
        angle_near(sites[0].angle, -3.0 * FRAC_PI_4 / 2.0);
        angle_near(sites[3].angle, sites[0].angle);
        assert_eq!(sites[3].kind, MarkerPosition::Mid);
        assert_eq!(sites[4].kind, MarkerPosition::Mid);
        let explicit = parsed("M0 0 L1 0 L0 0 Z")?;
        assert_eq!(explicit.len(), 4);
        Ok(())
    }

    #[test]
    fn exact_antiparallel_bisector_keeps_incoming_direction() {
        let sites = marker_sites_for_polyline(&[[0.0, 0.0], [1.0, 0.0], [0.0, 0.0]], false);
        angle_near(sites[1].angle, 0.0);
        angle_near(angle(Some([0.0, 1.0]), Some([0.0, -1.0])), FRAC_PI_2);
    }

    #[test]
    fn a_close_followed_by_drawing_does_not_rotate_the_original_start() -> Result<(), SvgError> {
        let sites = parsed("M0 0 L10 0 L10 10 Z L-10 0")?;
        assert_eq!(sites.len(), 5);
        angle_near(sites[0].angle, -3.0 * PI / 8.0);
        angle_near(sites[3].angle, -7.0 * PI / 8.0);
        assert_eq!(sites[3].kind, MarkerPosition::Mid);
        assert_eq!(sites[4].position, [-10.0, 0.0]);
        angle_near(sites[4].angle, PI);
        Ok(())
    }

    #[test]
    fn zero_length_subpaths_do_not_borrow_unrelated_tangents() -> Result<(), SvgError> {
        let sites = parsed("M0 0 L0 10 M20 20 L20 20 M30 30 L30 40")?;
        assert_eq!(sites.len(), 6);
        angle_near(sites[2].angle, 0.0);
        angle_near(sites[3].angle, 0.0);
        Ok(())
    }

    #[test]
    fn a_closed_subpath_resolves_zero_segments_before_bisecting_its_seam() -> Result<(), SvgError> {
        let sites = parsed("M0 0 L0 0 L10 0 L0 10 Z")?;
        assert_eq!(sites.len(), 5);
        angle_near(sites[0].angle, -FRAC_PI_4);
        angle_near(sites[1].angle, 0.0);
        angle_near(sites[4].angle, -FRAC_PI_4);
        Ok(())
    }

    #[test]
    fn basic_shape_sites_follow_svg_equivalent_paths() {
        let ellipse = marker_sites_for_ellipse(0.0, 0.0, 2.0, 1.0);
        assert_eq!(ellipse.len(), 5);
        assert_eq!(ellipse[0].position, [2.0, 0.0]);
        assert_eq!(ellipse[1].position, [0.0, 1.0]);
        angle_near(ellipse[0].angle, FRAC_PI_2);
        angle_near(ellipse[4].angle, FRAC_PI_2);
        let sharp = marker_sites_for_rect(0.0, 0.0, 10.0, 20.0, 0.0, 0.0);
        assert_eq!(sharp.len(), 5);
        angle_near(sharp[0].angle, -FRAC_PI_4);
        let rounded = marker_sites_for_rect(0.0, 0.0, 10.0, 20.0, 2.0, 3.0);
        assert_eq!(rounded.len(), 9);
        assert_eq!(rounded[0].position, [2.0, 0.0]);
        assert_eq!(rounded[2].position, [10.0, 3.0]);
        angle_near(rounded[0].angle, 0.0);
        angle_near(rounded[2].angle, FRAC_PI_2);
    }

    #[test]
    fn direction_handles_finite_extremes_without_overflow() {
        let huge = marker_sites_for_polyline(&[[-f64::MAX, 0.0], [f64::MAX, 0.0]], false);
        assert!(huge.iter().all(|site| site.angle == 0.0));
        let tiny = marker_sites_for_polyline(&[[0.0, 0.0], [f64::from_bits(1), 0.0]], false);
        assert!(tiny.iter().all(|site| site.angle == 0.0));
    }
}
