//! Continuous screen-space visibility for editable flat surface faces.
//!
//! Lumen writes depth in submission order, including for translucent or
//! zero-alpha untextured faces. A new face passes where it lies in front
//! of every previous writer. Triangle edges and window depth are affine in
//! screen coordinates. Subtract their intersecting half-planes, leaving
//! disjoint convex fragments with the original source-over paint.

use super::{SvgProjectionError, unsupported};
use crate::three_d::RasterTriangle;

type Point = [f64; 2];
type Polygon = Vec<Point>;
const GRID: usize = 16;
// Includes bin probes, candidate pairs, and vertices clipped. An export
// with almost no visible output can still encounter many earlier writers.
const MAX_WORK: usize = 8_000_000;

fn cross(a: Point, b: Point) -> f64 {
    a[0] * b[1] - a[1] * b[0]
}

fn sub(a: Point, b: Point) -> Point {
    [a[0] - b[0], a[1] - b[1]]
}

struct Face {
    points: [Point; 3],
    bounds: [f64; 4],
    origin_depth: f64,
    slope: Point,
}

impl Face {
    fn from_triangle(triangle: &RasterTriangle) -> Option<Self> {
        let mut vertices = triangle.vertices;
        let det = cross(
            sub(vertices[1].screen, vertices[0].screen),
            sub(vertices[2].screen, vertices[0].screen),
        );
        if det == 0.0 {
            return None;
        }
        if det < 0.0 {
            vertices.swap(1, 2);
        }
        let points = vertices.map(|v| v.screen);
        let e = sub(points[1], points[0]);
        let f = sub(points[2], points[0]);
        let z = vertices.map(|v| 0.5 * (1.0 + v.ndc_z));
        let d1 = z[1] - z[0];
        let d2 = z[2] - z[0];
        Some(Self {
            points,
            bounds: triangle.bounds,
            origin_depth: z[0],
            slope: [
                (d1 * f[1] - d2 * e[1]) / det.abs(),
                (e[0] * d2 - f[0] * d1) / det.abs(),
            ],
        })
    }

    fn depth(&self, p: Point) -> f64 {
        let v = sub(p, self.points[0]);
        self.origin_depth + self.slope[0] * v[0] + self.slope[1] * v[1]
    }

    fn side(&self, i: usize, p: Point) -> f64 {
        cross(
            sub(self.points[(i + 1) % 3], self.points[i]),
            sub(p, self.points[i]),
        )
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.bounds[0] < other.bounds[2]
            && other.bounds[0] < self.bounds[2]
            && self.bounds[1] < other.bounds[3]
            && other.bounds[1] < self.bounds[3]
    }
}

fn charge(work: &mut usize, units: usize) -> Result<(), SvgProjectionError> {
    *work = work
        .checked_sub(units)
        .ok_or(SvgProjectionError::GeometryLimit)?;
    Ok(())
}

fn has_area(p: &[Point]) -> bool {
    p.len() >= 3
        && p[1..]
            .windows(2)
            .any(|e| cross(sub(e[0], p[0]), sub(e[1], p[0])) != 0.0)
}

fn half(
    subject: &[Point],
    signed: impl Fn(Point) -> f64,
    work: &mut usize,
) -> Result<Polygon, SvgProjectionError> {
    charge(work, subject.len())?;
    let mut out = Vec::new();
    out.try_reserve_exact(subject.len() + 1)?;
    let mut a = subject[subject.len() - 1];
    let mut da = signed(a);
    for &b in subject {
        let db = signed(b);
        if (da < 0.0 && db > 0.0) || (da > 0.0 && db < 0.0) {
            let t = da / (da - db);
            out.push([a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])]);
        }
        if db >= 0.0 {
            out.push(b);
        }
        a = b;
        da = db;
    }
    Ok(out)
}

fn subtract(
    subject: Polygon,
    writer: &Face,
    current: &Face,
    visible: &mut Vec<Polygon>,
    work: &mut usize,
) -> Result<(), SvgProjectionError> {
    let mut overlap = subject.clone();
    for edge in 0..3 {
        overlap = half(&overlap, |p| writer.side(edge, p), work)?;
        if !has_area(&overlap) {
            visible.push(subject);
            return Ok(());
        }
    }
    let difference = |p| current.depth(p) - writer.depth(p);
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for &p in &overlap {
        let dz = difference(p);
        lo = lo.min(dz);
        hi = hi.max(dz);
    }
    // Equal quantized depth rejects the later writer. Flat and effectively
    // flat layers need no depth-plane approximation.
    let constant = |face: &Face| {
        let z = face.depth(overlap[0]) as f32;
        overlap
            .iter()
            .all(|&p| face.depth(p) as f32 == z)
            .then_some(z)
    };
    let both = constant(current).zip(constant(writer));
    if both.is_some_and(|(new, old)| new < old) || hi < -f64::from(f32::EPSILON) {
        visible.push(subject);
        return Ok(());
    }
    let whole_overlap = both.is_some() || lo >= 0.0;
    if !whole_overlap {
        // In [0,1] a tie after f32 rounding can widen the occluded side by
        // at most one depth ULP divided by the slope difference. Reserve
        // 0.05 px for that boundary and 0.05 px for native record rounding.
        let slope = sub(current.slope, writer.slope);
        if 0.05 * slope[0].hypot(slope[1]) < f64::from(f32::EPSILON) {
            return Err(unsupported(
                "near-coincident depth planes exceed SVG visibility precision",
            ));
        }
    }
    let mut inside = subject;
    for edge in 0..3 {
        let outside = half(&inside, |p| -writer.side(edge, p), work)?;
        if has_area(&outside) {
            visible.push(outside);
        }
        inside = half(&inside, |p| writer.side(edge, p), work)?;
    }
    if !whole_overlap {
        let front = half(&inside, |p| -difference(p), work)?;
        if has_area(&front) {
            visible.push(front);
        }
    }
    Ok(())
}

pub(super) struct DepthBuffer {
    writers: Vec<(Face, usize)>,
    bins: Vec<Vec<usize>>,
    size: (u32, u32),
    serial: usize,
    remaining_work: usize,
}

impl DepthBuffer {
    pub(super) fn new(size: (u32, u32)) -> Self {
        Self {
            writers: Vec::new(),
            bins: Vec::new(),
            size,
            serial: 0,
            remaining_work: MAX_WORK,
        }
    }

    pub(super) fn visible(
        &mut self,
        triangle: &RasterTriangle,
    ) -> Result<Vec<Polygon>, SvgProjectionError> {
        let Some(face) = Face::from_triangle(triangle) else {
            return Ok(Vec::new());
        };
        if !face.slope.iter().all(|x| x.is_finite()) {
            return Err(unsupported("non-finite projected depth plane"));
        }
        let bin = |coord: f64, size: u32| {
            ((coord / f64::from(size) * GRID as f64) as usize).min(GRID - 1)
        };
        let [x0, y0, x1, y1] = face.bounds;
        let x = bin(x0, self.size.0)..=bin(x1, self.size.0);
        let y = bin(y0, self.size.1)..=bin(y1, self.size.1);
        let cells = y.flat_map(|row| x.clone().map(move |col| row * GRID + col));
        if self.bins.is_empty() {
            self.bins.try_reserve_exact(GRID * GRID)?;
            self.bins.resize_with(GRID * GRID, Vec::new);
        }
        self.serial += 1;
        // Lumen's depth clear is 1.0f32, and equal depth fails. The midpoint
        // to the preceding f32 is the exact boundary for rounding to 1.0.
        let far = 1.0 - f64::from(f32::EPSILON) * 0.25;
        if face.points.iter().all(|&p| face.depth(p) >= far) {
            return Ok(Vec::new());
        }
        let initial = half(
            &face.points,
            |p| far - face.depth(p),
            &mut self.remaining_work,
        )?;
        let mut pieces = vec![initial];
        for cell in cells.clone() {
            charge(&mut self.remaining_work, self.bins[cell].len())?;
            for &index in &self.bins[cell] {
                let (writer, seen) = &mut self.writers[index];
                if *seen == self.serial {
                    continue;
                }
                *seen = self.serial;
                if !face.overlaps(writer) {
                    continue;
                }
                let mut next = Vec::new();
                for piece in pieces {
                    next.try_reserve(4)?;
                    subtract(piece, writer, &face, &mut next, &mut self.remaining_work)?;
                }
                if next.is_empty() {
                    return Ok(next);
                }
                pieces = next;
            }
        }
        for cell in cells {
            charge(&mut self.remaining_work, 1)?;
            self.bins[cell].try_reserve(1)?;
            self.bins[cell].push(self.writers.len());
        }
        self.writers.try_reserve(1)?;
        self.writers.push((face, self.serial));
        Ok(pieces)
    }
}
