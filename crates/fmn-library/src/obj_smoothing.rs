//! Missing OBJ corner normals, accumulated over source faces before their
//! triangulation can bias the weights. No renderer-specific representation.

use std::collections::{BTreeMap, btree_map::Entry};
use std::ops::Range;

use super::{ObjCorner, ObjError, ObjLimits, ObjMesh, Vec3, cross, sub};
use fmn_dmath::scalbn;

/// A signed binary64 significand with a wider exponent. OBJ source axes can
/// have unrelated units: even for finite vertices a cross-product term may
/// range from 2^-2148 to above 2^2048. Keep independent exponents until the
/// contributions to each normal component have been accumulated.
#[derive(Clone, Copy, Default)]
struct Scaled {
    significand: f64,
    exponent: i32,
}

impl Scaled {
    fn new(value: f64, exponent: i32) -> Self {
        if value == 0.0 {
            return Self::default();
        }
        let bits = value.abs().to_bits();
        let field = (bits >> 52) as i32;
        let shift = if field == 0 {
            63 - bits.leading_zeros() as i32 - 1074
        } else {
            field - 1023
        };
        Self {
            significand: scalbn(value, -shift),
            exponent: exponent + shift,
        }
    }

    fn add(self, other: Self) -> Self {
        if self.significand == 0.0 {
            return other;
        }
        if other.significand == 0.0 {
            return self;
        }
        let exponent = self.exponent.max(other.exponent);
        Self::new(self.at(exponent) + other.at(exponent), exponent)
    }

    /// FastTwoSum on scaled values. Preserve the rounding residual so a
    /// later face with opposite winding can expose a smaller contribution.
    fn add_with_residual(self, other: Self) -> (Self, Self) {
        if self.significand == 0.0 || other.significand == 0.0 {
            return (self.add(other), Self::default());
        }
        let (large, small) = if self.exponent > other.exponent
            || (self.exponent == other.exponent
                && self.significand.abs() >= other.significand.abs())
        {
            (self, other)
        } else {
            (other, self)
        };
        if large.exponent - small.exponent > 54 {
            return (large, small);
        }
        let addend = small.at(large.exponent);
        let sum = large.significand + addend;
        let residual = addend - (sum - large.significand);
        (
            Self::new(sum, large.exponent),
            Self::new(residual, large.exponent),
        )
    }

    fn at(self, exponent: i32) -> f64 {
        scalbn(self.significand, self.exponent - exponent)
    }
}

/// Return the signed integer significand and its power-of-two exponent.
/// Subnormals share the exponent of the smallest normal significand.
fn dyadic(value: f64) -> (i128, i32) {
    let bits = value.to_bits();
    let field = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1_u64 << 52) - 1);
    let mantissa = i128::from(if field == 0 {
        fraction
    } else {
        fraction | (1 << 52)
    });
    (
        if value.is_sign_negative() {
            -mantissa
        } else {
            mantissa
        },
        field.max(1) - 1075,
    )
}

/// Twice the projected signed area, using the original vertex coordinates.
/// Rounded edge differences can be identical even when all three source
/// vertices are distinct. In the conditioned path, sum the six shoelace
/// products exactly before converting their difference to floating point.
fn projected_area(points: [Vec3; 3], x: usize, y: usize) -> Scaled {
    // Finite binary64 products span bits -2148..=2047. Six such terms fit
    // in 66 base-2^64 digits, including the carry. Signed i128 digits leave
    // room to accumulate all six contributions before carrying.
    const BASE_EXP: i32 = -2148;
    const DIGITS: usize = 66;
    const MASK: i128 = u64::MAX as i128;
    let mut digits = [0_i128; DIGITS];
    let mut highest = 0;
    for i in 0..3 {
        let j = (i + 1) % 3;
        for (a, b, wind) in [(x, y, 1), (y, x, -1)] {
            let (am, ae) = dyadic(points[i][a]);
            let (bm, be) = dyadic(points[j][b]);
            let term = am * bm * wind;
            if term == 0 {
                continue;
            }
            let magnitude = term.unsigned_abs();
            let offset = (ae + be - BASE_EXP) as usize;
            let digit = offset / 64;
            let shift = offset % 64;
            let low = magnitude << shift;
            digits[digit] += term.signum() * i128::from(low as u64);
            digits[digit + 1] += term.signum() * i128::from((low >> 64) as u64);
            if shift > 0 {
                digits[digit + 2] +=
                    term.signum() * i128::from((magnitude >> (128 - shift)) as u64);
            }
            highest = highest.max(digit + 2);
        }
    }

    let digits = &mut digits[..=highest];
    let carry = |digits: &mut [i128]| {
        for i in 0..digits.len() - 1 {
            digits[i + 1] += digits[i] >> 64;
            digits[i] &= MASK;
        }
    };
    carry(digits);
    let negative = digits[highest] < 0;
    if negative {
        for digit in &mut *digits {
            *digit = -*digit;
        }
        carry(digits);
    }
    let Some(top) = digits.iter().rposition(|&digit| digit != 0) else {
        return Scaled::default();
    };
    // Keep the leading 53 bits and round once, using every lower bit to
    // distinguish exact ties. Orientation is fixed before this rounding.
    let last = digits[top] as u64;
    let last_bit = top * 64 + 63 - last.leading_zeros() as usize;
    let discard = last_bit.saturating_sub(52);
    let index = discard / 64;
    let shift = discard % 64;
    let mut leading = (digits[index] as u64) >> shift;
    if shift != 0 && index < top {
        leading |= (digits[index + 1] as u64) << (64 - shift);
    }
    if discard > 0 {
        let guard = discard - 1;
        let word = guard / 64;
        let mask = 1_i128 << (guard % 64);
        if digits[word] & mask != 0
            && (leading & 1 != 0
                || digits[word] & (mask - 1) != 0
                || digits[..word].iter().any(|&digit| digit != 0))
        {
            leading += 1;
        }
    }
    let magnitude = leading as f64;
    Scaled::new(
        if negative { -magnitude } else { magnitude },
        BASE_EXP + discard as i32,
    )
}

#[derive(Clone, Copy, Default)]
struct Area([Scaled; 3]);

impl Area {
    fn face(mesh: &ObjMesh, corners: &[ObjCorner]) -> Self {
        let origin = mesh.vertices[corners[0].vertex];
        let mut area = Self::default();
        let mut previous = mesh.vertices[corners[1].vertex];
        for corner in &corners[2..] {
            let next = mesh.vertices[corner.vertex];
            area.add(Self::triangle(origin, previous, next));
            previous = next;
        }
        area
    }

    fn triangle(origin: Vec3, previous: Vec3, next: Vec3) -> Self {
        let a = sub(previous, origin);
        let b = sub(next, origin);
        // Within this interval the products and their differences have room
        // for a full significand, even after near cancellation. Keep the
        // usual mesh import on plain binary64 cross products.
        const LOW: f64 = f64::from_bits((1023 - 450) << 52);
        const HIGH: f64 = f64::from_bits((1023 + 450) << 52);
        if a.into_iter()
            .chain(b)
            .all(|value| value == 0.0 || (LOW..=HIGH).contains(&value.abs()))
        {
            let area = cross(a, b);
            if !cancelling_products(a, b, area) {
                return Self(area.map(|value| Scaled::new(value, 0)));
            }
        }
        Self(std::array::from_fn(|i| {
            projected_area([origin, previous, next], (i + 1) % 3, (i + 2) % 3)
        }))
    }

    fn add(&mut self, area: Self) {
        for (sum, term) in self.0.iter_mut().zip(area.0) {
            *sum = sum.add(term);
        }
    }

    fn normal(self) -> Vec3 {
        let Some(exponent) = self
            .0
            .iter()
            .filter(|c| c.significand != 0.0)
            .map(|c| c.exponent)
            .max()
        else {
            return [0.0; 3];
        };
        let vector = self.0.map(|c| c.at(exponent));
        let largest = vector.into_iter().map(f64::abs).fold(0.0, f64::max);
        let bounded = vector.map(|value| value / largest);
        let length = bounded
            .iter()
            .map(|value| value * value)
            .sum::<f64>()
            .sqrt();
        bounded.map(|value| value / length)
    }
}

/// Two separately rounded products can hide the determinant entirely. Check
/// its rounding-error scale before trusting an ordinary cross product.
pub(super) fn cancelling_products(a: Vec3, b: Vec3, area: Vec3) -> bool {
    let products = [a[1] * b[2], a[2] * b[0], a[0] * b[1]];
    products.into_iter().zip(area).any(|(product, delta)| {
        product.is_normal() && delta.abs() <= product.abs() * (8.0 * f64::EPSILON)
    })
}

/// The same bounded area construction also serves hard faces when their raw
/// edge cross product underflows or overflows before normal normalization.
pub(super) fn face_normal(mesh: &ObjMesh, corners: &[ObjCorner]) -> Vec3 {
    Area::face(mesh, corners).normal()
}

struct SmoothFace {
    group: u64,
    line: usize,
    triangles: Range<usize>,
    area: Area,
}

/// A floating-point expansion per area component. Most vertices need only
/// the leading area. Retain lower terms only when adding faces rounds, so
/// a large cancelling pair cannot erase real geometry between its members.
#[derive(Default)]
struct SmoothArea {
    leading: Area,
    residuals: Vec<Area>,
}

impl SmoothArea {
    fn add(&mut self, mut incoming: Area, line: usize) -> Result<(), ObjError> {
        let mut accumulate = |term: &mut Area| {
            for (carry, value) in incoming.0.iter_mut().zip(&mut term.0) {
                (*carry, *value) = carry.add_with_residual(*value);
            }
            term.0.iter().any(|value| value.significand != 0.0)
        };
        self.residuals.retain_mut(&mut accumulate);
        let mut residual = self.leading;
        if accumulate(&mut residual) {
            self.residuals
                .try_reserve(1)
                .map_err(|_| ObjError::AllocationFailed {
                    line,
                    resource: "smoothing area residual",
                    requested: self.residuals.len().saturating_add(1),
                })?;
            self.residuals.push(residual);
        }
        self.leading = incoming;
        Ok(())
    }

    fn normal(&self) -> Vec3 {
        let mut total = Area::default();
        for &residual in &self.residuals {
            total.add(residual);
        }
        total.add(self.leading);
        total.normal()
    }
}

struct SmoothNormal {
    area: SmoothArea,
    last_face: usize,
    output: usize,
}

#[derive(Default)]
pub(super) struct Smoothing {
    group: u64,
    faces: Vec<SmoothFace>,
    // Only vertex/group pairs with at least one missing normal allocate a
    // generated normal. Fully explicit meshes need no synthetic normal budget.
    normals: BTreeMap<(u64, usize), SmoothNormal>,
}

impl Smoothing {
    pub(super) fn normal_count(&self) -> usize {
        self.normals.len()
    }

    pub(super) fn set_group(&mut self, args: &[&str], line: usize) -> Result<(), ObjError> {
        self.group = match args {
            ["off"] => 0,
            ["on"] => 1,
            [value] if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) => {
                value
                    .parse::<u64>()
                    .map_err(|_| ObjError::BadSmoothingGroup {
                        line,
                        token: (*value).to_owned(),
                    })?
            }
            _ => {
                return Err(ObjError::BadSmoothingGroup {
                    line,
                    token: args.join(" "),
                });
            }
        };
        Ok(())
    }

    pub(super) fn record_face(
        &mut self,
        mesh: &ObjMesh,
        corners: &[ObjCorner],
        triangles: Range<usize>,
        line: usize,
        limits: &ObjLimits,
    ) -> Result<(), ObjError> {
        if self.group == 0 {
            return Ok(());
        }
        for corner in corners.iter().filter(|corner| corner.normal.is_none()) {
            let key = (self.group, corner.vertex);
            let limit_reached =
                mesh.normals.len().saturating_add(self.normals.len()) >= limits.max_normals;
            if let Entry::Vacant(entry) = self.normals.entry(key) {
                if limit_reached {
                    return Err(ObjError::TooManyNormals {
                        line,
                        limit: limits.max_normals,
                    });
                }
                entry.insert(SmoothNormal {
                    area: SmoothArea::default(),
                    last_face: usize::MAX,
                    output: 0,
                });
            }
        }
        // Every face already consumed at least one admitted triangle. Retain
        // its bounded area/range, including explicit-normal faces which may
        // contribute to a missing normal on a later face in the same group.
        self.faces
            .try_reserve(1)
            .map_err(|_| ObjError::AllocationFailed {
                line,
                resource: "smoothing face",
                requested: self.faces.len().saturating_add(1),
            })?;
        self.faces.push(SmoothFace {
            group: self.group,
            line,
            triangles,
            area: Area::face(mesh, corners),
        });
        Ok(())
    }

    pub(super) fn finish(mut self, mesh: &mut ObjMesh) -> Result<(), ObjError> {
        if self.normals.is_empty() {
            return Ok(());
        }
        for (index, face) in self.faces.iter().enumerate() {
            for corner in mesh.triangles[face.triangles.clone()].iter().flatten() {
                if let Some(normal) = self.normals.get_mut(&(face.group, corner.vertex)) {
                    // A triangulation diagonal can repeat a vertex many times;
                    // the source polygon contributes its full area just once.
                    if normal.last_face != index {
                        normal.area.add(face.area, face.line)?;
                        normal.last_face = index;
                    }
                }
            }
        }
        mesh.normals
            .try_reserve_exact(self.normals.len())
            .map_err(|_| ObjError::AllocationFailed {
                line: self.faces.first().map_or(1, |face| face.line),
                resource: "generated normal",
                requested: self.normals.len(),
            })?;
        for normal in self.normals.values_mut() {
            normal.output = mesh.normals.len();
            mesh.normals.push(normal.area.normal());
        }
        for face in self.faces {
            for corner in mesh.triangles[face.triangles].iter_mut().flatten() {
                if corner.normal.is_none() {
                    let normal = self.normals.get(&(face.group, corner.vertex)).ok_or(
                        ObjError::InvalidPolygon {
                            line: face.line,
                            reason: "missing admitted smoothing normal",
                        },
                    )?;
                    corner.normal = Some(normal.output);
                }
            }
        }
        Ok(())
    }
}
