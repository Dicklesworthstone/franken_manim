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

    fn difference(point: f64, origin: f64) -> Self {
        let delta = point - origin;
        if delta.is_finite() {
            Self::new(delta, 0)
        } else {
            // Only this coordinate needs the extra exponent. Halving the
            // entire point could erase a subnormal on an independent axis.
            Self::new(point * 0.5 - origin * 0.5, 1)
        }
    }

    fn determinant(a: Self, b: Self, c: Self, d: Self) -> Self {
        let ab = a.significand * b.significand;
        let cd = c.significand * d.significand;
        let ab_exp = a.exponent + b.exponent;
        let cd_exp = c.exponent + d.exponent;
        // Each nonzero significand has magnitude in [1, 2). Only products
        // with nearby exponents can cancel. Align their exact 106-bit
        // products before subtracting; at most 108 magnitude bits are needed.
        if ab != 0.0 && cd != 0.0 && ab.signum() == cd.signum() && ab_exp.abs_diff(cd_exp) <= 2 {
            let integer = |value: f64| {
                let fraction = value.to_bits() & ((1_u64 << 52) - 1);
                let mantissa = i128::from((1_u64 << 52) | fraction);
                if value.is_sign_negative() {
                    -mantissa
                } else {
                    mantissa
                }
            };
            let base = ab_exp.min(cd_exp);
            let left = (integer(a.significand) * integer(b.significand)) << (ab_exp - base);
            let right = (integer(c.significand) * integer(d.significand)) << (cd_exp - base);
            #[allow(clippy::cast_precision_loss)]
            let difference = (left - right) as f64;
            return Self::new(difference, base - 104);
        }
        Self::new(ab, ab_exp).add(Self::new(-cd, cd_exp))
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

    fn at(self, exponent: i32) -> f64 {
        scalbn(self.significand, self.exponent - exponent)
    }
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
        let edge = |point: Vec3| {
            std::array::from_fn::<_, 3, _>(|i| Scaled::difference(point[i], origin[i]))
        };
        let a = edge(previous);
        let b = edge(next);
        Self(std::array::from_fn(|i| {
            let j = (i + 1) % 3;
            let k = (i + 2) % 3;
            Scaled::determinant(a[j], b[k], a[k], b[j])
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

struct SmoothNormal {
    area: Area,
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
                    area: Area::default(),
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
                        normal.area.add(face.area);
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
