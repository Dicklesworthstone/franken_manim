//! The deterministic 3D surface, depth, lighting, texture, and true-dot plane
//! (§10.4–§10.6, fm-0gy).
//!
//! This is part of Lumen's one semantic renderer: commands stay in painter
//! order, while `depth_test` is an opt-in per-fragment operation inside that
//! sequence. Each fine tile owns its own `f32` depth samples, so workers are
//! write-disjoint and thread assignment cannot alter bytes.
//!
//! Surface meshes keep the Reference's fixed UV-grid triangles. Homogeneous
//! clipping precedes perspective division, attributes interpolate
//! perspective-correctly, and untextured Surface lighting is evaluated at
//! vertices then Gouraud-interpolated like the pinned Reference. Textured
//! surfaces retain its fragment-lighting and two-texture `dark_shift`
//! crossfade. `dark_shift` is deliberately absent from [`finalize_color`].

use std::collections::TryReserveError;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use fmn_core::color::{LinearRgba, PremulRgba};
use fmn_core::types::Vec3;
use fmn_frame::{
    FrameBuffer, FrameError, FrameLayout, PixelFormat, transfer::srgb_decode as srgb_eotf,
};

use crate::arena::{Pool, Sink};
use crate::bin::{ScreenMap, Tiling};
use crate::bloom::Bloom;
use crate::camera::{
    Camera, CameraError, ClippedFillQuadratic, ClippedQuadratic, EdgeSampleLimit, Projection,
};
#[cfg(test)]
use crate::engine::RENDERER_VERSION;
use crate::engine::{
    CertifiedBuildTier, CertifiedScalar, EngineIdentity, EngineKind, FastBuildTier, FastScalar,
    FrameJobError, NativeScopedSpawner, PixelKernel, ScopedSpawner, Tier, run_scoped_workers,
};
use crate::fill::{self, GradientField, MonoPiece, RationalPiece};
use crate::plan::RenderPlan;
use crate::stroke::{aa_coverage, stroke_rgba_at};
use crate::table::{Segment, Style, reparameterize_arc_length, retains_normalized_arc_length};
use crate::texture::{SamplerPolicy, Texture};

mod projection_cache;
pub(crate) use projection_cache::CameraProjectionCache;
pub use projection_cache::CameraProjectionStats;

/// Surface's kept `(reflectiveness, gloss, shadow)` defaults.
pub const SURFACE_SHADING: Vec3 = [0.3, 0.2, 0.4];
/// TexturedSurface light/dark crossfade half-width. Not a lighting term.
pub const DARK_SHIFT: f64 = 0.2;
/// GlowDot's kept radial exponent.
pub const GLOW_DOT_FACTOR: f64 = 2.0;
/// True-dot silhouette AA width in output pixels.
pub const TRUE_DOT_AA_WIDTH: f64 = 2.0;

/// Admission limits for camera-bound 3D preparation.
///
/// These bounds cover the retained rows published by one [`ThreeDJob`]. The
/// defaults match the million-command ceiling used by the retained 2D plan and
/// allow four-way geometric amplification before refusing derived curves,
/// fill pieces, or raster triangles. Callers with a deliberately larger,
/// provisioned scene can use [`ThreeDJob::new_with_limits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreeDPreparationLimits {
    /// Maximum painter-ordered commands, including clipped-empty commands.
    pub max_draws: u64,
    /// Maximum projected stroke-curve pieces across vector commands.
    pub max_projected_curves: u64,
    /// Maximum monotone fill pieces across vector commands.
    pub max_fill_pieces: u64,
    /// Maximum clipped raster triangles across surfaces and true dots.
    pub max_raster_triangles: u64,
    /// Maximum logical bytes admitted across retained rows and owned
    /// preparation buffers.
    ///
    /// Temporary buffers are charged when created and are not credited back
    /// during the same compile, making this a conservative bound on peak
    /// ownership rather than an allocator-capacity estimate.
    pub max_working_bytes: u64,
}

impl Default for ThreeDPreparationLimits {
    fn default() -> Self {
        Self {
            max_draws: 1 << 20,
            max_projected_curves: 1 << 22,
            max_fill_pieces: 1 << 22,
            max_raster_triangles: 1 << 22,
            max_working_bytes: 2 * 1024 * 1024 * 1024,
        }
    }
}

fn add(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn mul(value: Vec3, scalar: f64) -> Vec3 {
    [value[0] * scalar, value[1] * scalar, value[2] * scalar]
}

fn dot(a: Vec3, b: Vec3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: Vec3, b: Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn length(value: Vec3) -> f64 {
    dot(value, value).sqrt()
}

pub(crate) fn normalize(value: Vec3) -> Option<Vec3> {
    let magnitude = length(value);
    if magnitude != 0.0 && magnitude.is_finite() {
        // Keep the ordinary certified arithmetic, including its rounding.
        return Some(mul(value, 1.0 / magnitude));
    }
    if !finite3(value) {
        return None;
    }
    let scale = value.into_iter().map(f64::abs).fold(0.0_f64, f64::max);
    if scale == 0.0 {
        return None;
    }
    // A finite direction can have an overflowing or underflowing squared
    // length. Bound its components before squaring; the new length is in
    // [1, sqrt(3)], even when the original components are subnormal.
    let bounded = value.map(|component| component / scale);
    Some(mul(bounded, 1.0 / length(bounded)))
}

fn finite3(value: Vec3) -> bool {
    value.iter().all(|component| component.is_finite())
}

/// The native disc's normal and radius-scaled billboard axes. SVG publication
/// shares this construction: point placement moves the center, not the radius.
pub(crate) fn dot_billboard_axes(location: Vec3, center: Vec3, radius: f64) -> [Vec3; 3] {
    let to_camera = normalize(sub(location, center)).unwrap_or([0.0, 0.0, 1.0]);
    let mut right = normalize(cross([0.0, 1.0, 1.0], to_camera));
    if right.is_none() {
        right = normalize(cross([1.0, 0.0, 0.0], to_camera));
    }
    let right = mul(right.unwrap_or([1.0, 0.0, 0.0]), radius);
    let up = mul(
        normalize(cross(to_camera, right)).unwrap_or([0.0, 1.0, 0.0]),
        radius,
    );
    [to_camera, right, up]
}

fn rgba_array(color: LinearRgba) -> [f64; 4] {
    [color.r, color.g, color.b, color.a]
}

fn array_rgba(color: [f64; 4]) -> LinearRgba {
    LinearRgba {
        r: color[0],
        g: color[1],
        b: color[2],
        a: color[3],
    }
}

/// The Reference's resilient triangle normal.
///
/// Collinear points first choose the normal in the plane shared with z; a
/// z-axis line falls back to `(0, -1, 0)`.
#[must_use]
pub fn unit_normal(p0: Vec3, p1: Vec3, p2: Vec3) -> Vec3 {
    let v1 = normalize(sub(p1, p0)).unwrap_or([0.0; 3]);
    let v2 = normalize(sub(p2, p0)).unwrap_or([0.0; 3]);
    let first = cross(v1, v2);
    if length(first) > 1e-6 {
        return normalize(first).unwrap_or([0.0, -1.0, 0.0]);
    }
    let combined = add(v1, v2);
    let second = cross(cross(combined, [0.0, 0.0, 1.0]), combined);
    if length(second) > 1e-6 {
        return normalize(second).unwrap_or([0.0, -1.0, 0.0]);
    }
    [0.0, -1.0, 0.0]
}

/// The kept `finalize_color` / `add_light` formula.
///
/// `shading = (reflectiveness, gloss, shadow)`. The Reference evaluates its
/// artistic white/black mixes on sRGB-coded shader inputs. FrankenManim
/// therefore encodes this linear-light input, performs that exact unclamped
/// mix, then decodes the result for its linear compositor. Alpha is unchanged.
/// `dark_shift` is not accepted here because G0-2 proved it belongs only to
/// the two-texture crossfade.
#[must_use]
pub fn finalize_color(
    color: LinearRgba,
    point: Vec3,
    unit_normal: Vec3,
    shading: Vec3,
    light_position: Vec3,
    camera_position: Vec3,
) -> LinearRgba {
    if shading == [0.0; 3] {
        return color;
    }
    let Some(to_camera) = normalize(sub(camera_position, point)) else {
        return color;
    };
    let Some(to_light) = normalize(sub(light_position, point)) else {
        return color;
    };
    let light_to_normal = dot(to_light, unit_normal);
    let mut bright_factor = light_to_normal.max(0.0) * shading[0];
    let incoming = mul(to_light, -1.0);
    let reflection = sub(incoming, mul(unit_normal, 2.0 * dot(incoming, unit_normal)));
    let light_to_camera = dot(reflection, to_camera);
    bright_factor +=
        shading[1] * fmn_dmath::exp(-3.0 * (1.0 - light_to_camera) * (1.0 - light_to_camera));

    let mut encoded = [
        fmn_frame::transfer::srgb_encode(color.r),
        fmn_frame::transfer::srgb_encode(color.g),
        fmn_frame::transfer::srgb_encode(color.b),
    ];
    for component in &mut encoded {
        *component += (1.0 - *component) * bright_factor;
    }
    if light_to_normal < 0.0 {
        let shadow = (-light_to_normal).max(0.0) * shading[2];
        for component in &mut encoded {
            *component += (0.0 - *component) * shadow;
        }
    }
    LinearRgba {
        r: srgb_eotf(encoded[0]),
        g: srgb_eotf(encoded[1]),
        b: srgb_eotf(encoded[2]),
        a: color.a,
    }
}

/// `smoothstep(edge0, edge1, value)`.
#[must_use]
pub fn smoothstep(edge0: f64, edge1: f64, value: f64) -> f64 {
    if edge0 == edge1 {
        return if value >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The true-dot fragment alpha multiplier at normalized radius `r`.
#[must_use]
pub fn true_dot_alpha(r: f64, scaled_aa_width: f64, glow_factor: f64) -> f64 {
    if !r.is_finite() || r > 1.0 || r < 0.0 {
        return 0.0;
    }
    let mut alpha = 1.0;
    if glow_factor > 0.0 {
        alpha *= fmn_dmath::pow(1.0 - r, glow_factor);
    }
    let width = scaled_aa_width.max(f64::EPSILON);
    let edge = ((1.0 - r) / width).clamp(0.0, 1.0);
    alpha * edge * edge * (3.0 - 2.0 * edge)
}

/// One fixed-grid surface vertex.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SurfaceVertex {
    /// World-space position.
    pub point: Vec3,
    /// World-space unit-normal direction.
    pub normal: Vec3,
    /// Linear-light straight vertex color.
    pub color: LinearRgba,
    /// Top-left-origin normalized image coordinates.
    pub uv: [f64; 2],
    /// Additional per-vertex opacity.
    pub opacity: f64,
}

impl SurfaceVertex {
    /// An untextured vertex.
    #[must_use]
    pub const fn colored(point: Vec3, normal: Vec3, color: LinearRgba) -> Self {
        Self {
            point,
            normal,
            color,
            uv: [0.0; 2],
            opacity: 1.0,
        }
    }

    /// A textured vertex. Color remains available for future tinting but
    /// texture materials consume only its alpha through `opacity`.
    #[must_use]
    pub const fn textured(point: Vec3, normal: Vec3, uv: [f64; 2], opacity: f64) -> Self {
        Self {
            point,
            normal,
            color: LinearRgba {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 1.0,
            },
            uv,
            opacity,
        }
    }
}

/// Validated triangle mesh.
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceMesh {
    vertices: Vec<SurfaceVertex>,
    indices: Vec<u32>,
    resolution: Option<(u32, u32)>,
    camera_sort_faces: bool,
    camera_sort_center: Option<Vec3>,
}

/// Mesh/job construction refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreeDError {
    /// The requested CPU policy names another renderer version or an annex.
    Engine(FrameJobError),
    /// Triangle index list was not a multiple of three.
    IncompleteTriangle,
    /// An index named no vertex.
    IndexOutOfBounds,
    /// UV resolution did not match the vertex count.
    ResolutionMismatch,
    /// A UV grid would require vertices beyond the `u32` index contract.
    VertexCapacityExceeded {
        /// Vertices implied by the requested resolution.
        vertices: u64,
    },
    /// A UV grid's triangle indices do not fit this target address space.
    IndexCapacityExceeded {
        /// Indices required by the Reference's six-index cell pattern.
        indices: u64,
    },
    /// A preflighted UV-grid index buffer could not be reserved.
    AllocationFailed {
        /// Indices required by the Reference's six-index cell pattern.
        indices: u64,
    },
    /// Aggregate camera-bound preparation exceeded a declared ceiling.
    PreparationLimitExceeded {
        /// Stable retained resource name.
        resource: &'static str,
        /// Inclusive configured ceiling.
        limit: u64,
        /// Exact requested amount.
        requested: u64,
    },
    /// Aggregate preparation size arithmetic overflowed before allocation.
    PreparationSizeOverflow {
        /// Stable resource name.
        resource: &'static str,
    },
    /// The allocator refused a fully preflighted preparation reservation.
    PreparationAllocationFailed {
        /// Stable destination name.
        resource: &'static str,
        /// Exact total row count requested.
        requested: u64,
    },
    /// A vertex or draw parameter contained NaN or infinity.
    NonFinite,
    /// Dot radius was negative. A zero-radius dot has no coverage.
    InvalidRadius,
    /// Dot anti-alias width was negative.
    InvalidAntiAliasWidth,
    /// A retained-vector command named no instance in its plan.
    InvalidVectorInstance,
    /// An immutable projection was rebound to a different camera or draw layout.
    ProjectionMismatch,
    /// Camera clipping left a horizon crossing for the rational fill.
    UnclippedHorizon,
    /// Perspective subdivision hit its declared depth cap.
    PerspectiveToleranceExceeded,
    /// A non-planar fill opted into depth testing, for which no single
    /// fragment-depth surface exists.
    NonPlanarVectorDepth,
    /// A non-planar fill requested an interior color field, whose geometry
    /// cannot be represented in one object-space plane.
    NonPlanarVectorGradient,
    /// A non-planar fill requested point/normal lighting, whose interior has
    /// no single object-space surface.
    NonPlanarVectorShading,
}

impl std::fmt::Display for ThreeDError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Engine(error) => write!(f, "3D engine: {error}"),
            Self::IncompleteTriangle => {
                f.write_str("surface index list must contain complete triangles")
            }
            Self::IndexOutOfBounds => f.write_str("surface triangle index exceeds vertex count"),
            Self::ResolutionMismatch => {
                f.write_str("surface UV resolution does not match its vertex count")
            }
            Self::VertexCapacityExceeded { vertices } => write!(
                f,
                "surface UV resolution needs {vertices} vertices, exceeding u32 index capacity"
            ),
            Self::IndexCapacityExceeded { indices } => write!(
                f,
                "surface UV grid needs {indices} indices, exceeding this target address space"
            ),
            Self::AllocationFailed { indices } => {
                write!(f, "could not reserve {indices} surface UV-grid indices")
            }
            Self::PreparationLimitExceeded {
                resource,
                limit,
                requested,
            } => write!(
                f,
                "3D {resource} needs {requested}, exceeding the configured limit {limit}"
            ),
            Self::PreparationSizeOverflow { resource } => {
                write!(f, "3D {resource} size overflowed during preparation")
            }
            Self::PreparationAllocationFailed {
                resource,
                requested,
            } => write!(
                f,
                "could not reserve {requested} rows for 3D {resource} preparation"
            ),
            Self::NonFinite => f.write_str("3D draw data must be finite"),
            Self::InvalidRadius => f.write_str("true-dot radius must be non-negative"),
            Self::InvalidAntiAliasWidth => {
                f.write_str("true-dot anti-alias width must be non-negative")
            }
            Self::InvalidVectorInstance => {
                f.write_str("retained vector draw names no render-plan instance")
            }
            Self::ProjectionMismatch => {
                f.write_str("retained projection does not match its camera or draw bindings")
            }
            Self::UnclippedHorizon => {
                f.write_str("camera clipping left a vector curve crossing the horizon")
            }
            Self::PerspectiveToleranceExceeded => {
                f.write_str("perspective vector subdivision exceeded its declared depth cap")
            }
            Self::NonPlanarVectorDepth => {
                f.write_str("depth-tested vector fills must lie in one world-space plane")
            }
            Self::NonPlanarVectorGradient => {
                f.write_str("gradient vector fills must lie in one world-space plane")
            }
            Self::NonPlanarVectorShading => {
                f.write_str("shaded vector fills must lie in one world-space plane")
            }
        }
    }
}

impl std::error::Error for ThreeDError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Engine(error) => Some(error),
            _ => None,
        }
    }
}

pub(crate) fn validate_cpu_identity(identity: EngineIdentity) -> Result<(), ThreeDError> {
    identity.validate_cpu().map_err(ThreeDError::Engine)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreparationRows {
    Draws,
    ProjectedCurves,
    FillPieces,
    RasterTriangles,
}

impl PreparationRows {
    const fn resource(self) -> &'static str {
        match self {
            Self::Draws => "draw rows",
            Self::ProjectedCurves => "projected curves",
            Self::FillPieces => "fill pieces",
            Self::RasterTriangles => "raster triangles",
        }
    }

    const fn limit(self, limits: ThreeDPreparationLimits) -> u64 {
        match self {
            Self::Draws => limits.max_draws,
            Self::ProjectedCurves => limits.max_projected_curves,
            Self::FillPieces => limits.max_fill_pieces,
            Self::RasterTriangles => limits.max_raster_triangles,
        }
    }
}

#[derive(Debug)]
struct PreparationBudget {
    limits: ThreeDPreparationLimits,
    draws: u64,
    projected_curves: u64,
    fill_pieces: u64,
    raster_triangles: u64,
    working_bytes: u64,
}

impl PreparationBudget {
    const fn new(limits: ThreeDPreparationLimits) -> Self {
        Self {
            limits,
            draws: 0,
            projected_curves: 0,
            fill_pieces: 0,
            raster_triangles: 0,
            working_bytes: 0,
        }
    }

    const fn rows(&self, resource: PreparationRows) -> u64 {
        match resource {
            PreparationRows::Draws => self.draws,
            PreparationRows::ProjectedCurves => self.projected_curves,
            PreparationRows::FillPieces => self.fill_pieces,
            PreparationRows::RasterTriangles => self.raster_triangles,
        }
    }

    fn set_rows(&mut self, resource: PreparationRows, rows: u64) {
        match resource {
            PreparationRows::Draws => self.draws = rows,
            PreparationRows::ProjectedCurves => self.projected_curves = rows,
            PreparationRows::FillPieces => self.fill_pieces = rows,
            PreparationRows::RasterTriangles => self.raster_triangles = rows,
        }
    }

    fn admitted<T>(
        &self,
        resource: PreparationRows,
        additional: usize,
    ) -> Result<(u64, u64), ThreeDError> {
        let additional =
            u64::try_from(additional).map_err(|_| ThreeDError::PreparationSizeOverflow {
                resource: resource.resource(),
            })?;
        let requested = self.rows(resource).checked_add(additional).ok_or(
            ThreeDError::PreparationSizeOverflow {
                resource: resource.resource(),
            },
        )?;
        let limit = resource.limit(self.limits);
        if requested > limit {
            return Err(ThreeDError::PreparationLimitExceeded {
                resource: resource.resource(),
                limit,
                requested,
            });
        }
        if resource == PreparationRows::ProjectedCurves && requested > u64::from(u32::MAX) {
            return Err(ThreeDError::PreparationLimitExceeded {
                resource: "projected curve indices",
                limit: u64::from(u32::MAX),
                requested,
            });
        }
        let row_bytes = u64::try_from(std::mem::size_of::<T>()).map_err(|_| {
            ThreeDError::PreparationSizeOverflow {
                resource: "preparation working bytes",
            }
        })?;
        let additional_bytes =
            additional
                .checked_mul(row_bytes)
                .ok_or(ThreeDError::PreparationSizeOverflow {
                    resource: "preparation working bytes",
                })?;
        let working_bytes = self.working_bytes.checked_add(additional_bytes).ok_or(
            ThreeDError::PreparationSizeOverflow {
                resource: "preparation working bytes",
            },
        )?;
        if working_bytes > self.limits.max_working_bytes {
            return Err(ThreeDError::PreparationLimitExceeded {
                resource: "preparation working bytes",
                limit: self.limits.max_working_bytes,
                requested: working_bytes,
            });
        }
        Ok((requested, working_bytes))
    }

    fn reserve_rows<T>(
        &mut self,
        output: &mut Vec<T>,
        resource: PreparationRows,
        additional: usize,
    ) -> Result<(), ThreeDError> {
        let (requested, working_bytes) = self.admitted::<T>(resource, additional)?;
        output
            .try_reserve(additional)
            .map_err(|_| ThreeDError::PreparationAllocationFailed {
                resource: resource.resource(),
                requested,
            })?;
        self.set_rows(resource, requested);
        self.working_bytes = working_bytes;
        Ok(())
    }

    fn charge_rows<T>(
        &mut self,
        resource: PreparationRows,
        additional: usize,
    ) -> Result<(), ThreeDError> {
        let (requested, working_bytes) = self.admitted::<T>(resource, additional)?;
        self.set_rows(resource, requested);
        self.working_bytes = working_bytes;
        Ok(())
    }

    fn remaining_rows<T>(&self, resource: PreparationRows) -> usize {
        let absolute_limit = if resource == PreparationRows::ProjectedCurves {
            resource.limit(self.limits).min(u64::from(u32::MAX))
        } else {
            resource.limit(self.limits)
        };
        let count = absolute_limit.saturating_sub(self.rows(resource));
        let row_bytes = u64::try_from(std::mem::size_of::<T>()).unwrap_or(u64::MAX);
        let bytes = self
            .limits
            .max_working_bytes
            .saturating_sub(self.working_bytes)
            .checked_div(row_bytes)
            .unwrap_or(u64::MAX);
        usize::try_from(count.min(bytes)).unwrap_or(usize::MAX)
    }

    fn reserve_retained<T>(
        &mut self,
        output: &mut Vec<T>,
        resource: &'static str,
        additional: usize,
    ) -> Result<(), ThreeDError> {
        let working_bytes = self.admitted_buffer::<T>(resource, additional)?;
        let requested = output
            .len()
            .checked_add(additional)
            .and_then(|value| u64::try_from(value).ok())
            .unwrap_or(u64::MAX);
        output
            .try_reserve(additional)
            .map_err(|_| ThreeDError::PreparationAllocationFailed {
                resource,
                requested,
            })?;
        self.working_bytes = working_bytes;
        Ok(())
    }

    fn charge_buffer<T>(
        &mut self,
        resource: &'static str,
        additional: usize,
    ) -> Result<(), ThreeDError> {
        self.working_bytes = self.admitted_buffer::<T>(resource, additional)?;
        Ok(())
    }

    fn admitted_buffer<T>(
        &self,
        resource: &'static str,
        additional: usize,
    ) -> Result<u64, ThreeDError> {
        let additional_u64 = u64::try_from(additional)
            .map_err(|_| ThreeDError::PreparationSizeOverflow { resource })?;
        let row_bytes = u64::try_from(std::mem::size_of::<T>()).map_err(|_| {
            ThreeDError::PreparationSizeOverflow {
                resource: "preparation working bytes",
            }
        })?;
        let additional_bytes =
            additional_u64
                .checked_mul(row_bytes)
                .ok_or(ThreeDError::PreparationSizeOverflow {
                    resource: "preparation working bytes",
                })?;
        let working_bytes = self.working_bytes.checked_add(additional_bytes).ok_or(
            ThreeDError::PreparationSizeOverflow {
                resource: "preparation working bytes",
            },
        )?;
        if working_bytes > self.limits.max_working_bytes {
            return Err(ThreeDError::PreparationLimitExceeded {
                resource: "preparation working bytes",
                limit: self.limits.max_working_bytes,
                requested: working_bytes,
            });
        }
        Ok(working_bytes)
    }

    fn remaining_buffer_rows<T>(&self) -> usize {
        let row_bytes = u64::try_from(std::mem::size_of::<T>()).unwrap_or(u64::MAX);
        let rows = self
            .limits
            .max_working_bytes
            .saturating_sub(self.working_bytes)
            .checked_div(row_bytes)
            .unwrap_or(u64::MAX);
        usize::try_from(rows).unwrap_or(usize::MAX)
    }
}

fn reserve_temporary<T>(
    budget: &mut PreparationBudget,
    output: &mut Vec<T>,
    resource: &'static str,
    additional: usize,
) -> Result<(), ThreeDError> {
    budget.reserve_retained(output, resource, additional)
}

fn camera_preparation_error(
    error: CameraError,
    budget: &PreparationBudget,
    clip_piece_bytes: u64,
) -> ThreeDError {
    match error {
        CameraError::ClipLimitExceeded { requested, .. } => {
            let requested = u64::try_from(requested)
                .unwrap_or(u64::MAX)
                .saturating_mul(2)
                .saturating_mul(clip_piece_bytes);
            ThreeDError::PreparationLimitExceeded {
                resource: "preparation working bytes",
                limit: budget.limits.max_working_bytes,
                requested: budget.working_bytes.saturating_add(requested),
            }
        }
        CameraError::AllocationFailed {
            resource,
            requested,
        } => ThreeDError::PreparationAllocationFailed {
            resource,
            requested: u64::try_from(requested).unwrap_or(u64::MAX),
        },
        _ => ThreeDError::NonFinite,
    }
}

fn checked_uv_grid_layout(resolution: (u32, u32)) -> Result<(u64, u64), ThreeDError> {
    let (nu, nv) = resolution;
    let vertices = u64::from(nu) * u64::from(nv);
    if vertices > u64::from(u32::MAX) + 1 {
        return Err(ThreeDError::VertexCapacityExceeded { vertices });
    }
    if nu == 0 || nv == 0 {
        return Ok((vertices, 0));
    }
    let indices = u64::from(nu - 1)
        .checked_mul(u64::from(nv - 1))
        .and_then(|cells| cells.checked_mul(6))
        .ok_or(ThreeDError::VertexCapacityExceeded { vertices })?;
    Ok((vertices, indices))
}

fn allocate_indices(indices: u64) -> Result<Vec<u32>, ThreeDError> {
    let requested =
        usize::try_from(indices).map_err(|_| ThreeDError::IndexCapacityExceeded { indices })?;
    let mut values = Vec::new();
    values
        .try_reserve_exact(requested)
        .map_err(|_| ThreeDError::AllocationFailed { indices })?;
    Ok(values)
}

impl SurfaceMesh {
    /// Validate an explicitly indexed mesh.
    pub fn new(vertices: Vec<SurfaceVertex>, indices: Vec<u32>) -> Result<Self, ThreeDError> {
        validate_vertices(&vertices)?;
        if !indices.len().is_multiple_of(3) {
            return Err(ThreeDError::IncompleteTriangle);
        }
        if indices
            .iter()
            .any(|&index| index as usize >= vertices.len())
        {
            return Err(ThreeDError::IndexOutOfBounds);
        }
        Ok(Self {
            vertices,
            indices,
            resolution: None,
            camera_sort_faces: false,
            camera_sort_center: None,
        })
    }

    /// Apply the Reference's six-index pattern to an `(nu, nv)` UV grid.
    pub fn from_uv_grid(
        vertices: Vec<SurfaceVertex>,
        resolution: (u32, u32),
    ) -> Result<Self, ThreeDError> {
        validate_vertices(&vertices)?;
        let (nu, nv) = resolution;
        let (expected, index_count) = checked_uv_grid_layout(resolution)?;
        if usize::try_from(expected).ok() != Some(vertices.len()) {
            return Err(ThreeDError::ResolutionMismatch);
        }
        let mut indices = allocate_indices(index_count)?;
        if nu > 0 && nv > 0 {
            for u in 0..nu - 1 {
                for v in 0..nv - 1 {
                    let top_left = u * nv + v;
                    let bottom_left = (u + 1) * nv + v;
                    let top_right = top_left + 1;
                    let bottom_right = bottom_left + 1;
                    indices.extend_from_slice(&[
                        top_left,
                        bottom_left,
                        top_right,
                        top_right,
                        bottom_left,
                        bottom_right,
                    ]);
                }
            }
        }
        Ok(Self {
            vertices,
            indices,
            resolution: Some(resolution),
            camera_sort_faces: false,
            camera_sort_center: None,
        })
    }

    /// Apply a complete order validated by the retained surface owner before
    /// pruning holes. The grid shape, vertices and their attributes stay intact.
    pub(crate) fn apply_face_order(&mut self, order: &[u32]) -> Result<(), ThreeDError> {
        let triangles = self.indices.as_chunks::<3>().0;
        if triangles.len() != order.len() {
            return Err(ThreeDError::ResolutionMismatch);
        }
        let mut indices = Vec::new();
        indices.try_reserve_exact(self.indices.len()).map_err(|_| {
            ThreeDError::AllocationFailed {
                indices: self.indices.len() as u64,
            }
        })?;
        for &face in order {
            indices.extend_from_slice(
                triangles
                    .get(face as usize)
                    .ok_or(ThreeDError::IndexOutOfBounds)?,
            );
        }
        self.indices = indices;
        Ok(())
    }

    /// Remove triangles without changing their order, vertex records or UV
    /// parameterization. This operates after the ordinary mesh admission, so
    /// sparse grids retain the same dimension and index-capacity checks.
    pub fn retain_triangles(&mut self, mut keep: impl FnMut([u32; 3]) -> bool) {
        let mut written = 0;
        for read in (0..self.indices.len()).step_by(3) {
            let triangle = [
                self.indices[read],
                self.indices[read + 1],
                self.indices[read + 2],
            ];
            if keep(triangle) {
                self.indices[written..written + 3].copy_from_slice(&triangle);
                written += 3;
            }
        }
        self.indices.truncate(written);
    }

    /// Vertices in UV-grid order.
    #[must_use]
    pub fn vertices(&self) -> &[SurfaceVertex] {
        &self.vertices
    }

    /// Triangle indices, three per triangle.
    #[must_use]
    pub fn indices(&self) -> &[u32] {
        &self.indices
    }

    /// Fixed UV resolution, when this mesh came from a grid.
    #[must_use]
    pub const fn resolution(&self) -> Option<(u32, u32)> {
        self.resolution
    }

    /// Sort this mesh's faces for each immutable camera projection. Indices and
    /// vertex attributes remain in their authored order; only the compiled draw
    /// sequence changes. Equal-depth faces use their original triangle ordinal.
    /// The direction runs from the bounds center of all valid vertices toward
    /// the camera, including vertices that belong to no surviving triangle.
    #[must_use]
    pub fn always_sort_to_camera(mut self) -> Self {
        self.camera_sort_faces = true;
        if self.camera_sort_center.is_none() {
            self.camera_sort_center = Some(surface_bounds_center(
                self.vertices.iter().map(|vertex| vertex.point),
            ));
        }
        self
    }

    // Retained masked surfaces keep inert placeholders in the UV grid. Their
    // valid geometry center must be supplied before camera sorting is enabled.
    pub(crate) fn set_camera_sort_center(&mut self, center: Vec3) {
        self.camera_sort_center = Some(center);
    }
}

fn surface_bounds_center(points: impl IntoIterator<Item = Vec3>) -> Vec3 {
    let mut points = points.into_iter();
    let Some(first) = points.next() else {
        return [0.0; 3];
    };
    let mut low = first;
    let mut high = first;
    for point in points {
        for axis in 0..3 {
            low[axis] = low[axis].min(point[axis]);
            high[axis] = high[axis].max(point[axis]);
        }
    }
    // Half first keeps the center finite even for large same-sign bounds.
    std::array::from_fn(|axis| low[axis] * 0.5 + high[axis] * 0.5)
}

fn validate_vertices(vertices: &[SurfaceVertex]) -> Result<(), ThreeDError> {
    let valid = vertices.iter().all(|vertex| {
        finite3(vertex.point)
            && finite3(vertex.normal)
            && vertex.uv.iter().all(|component| component.is_finite())
            && [
                vertex.color.r,
                vertex.color.g,
                vertex.color.b,
                vertex.color.a,
                vertex.opacity,
            ]
            .iter()
            .all(|component| component.is_finite())
    });
    if valid {
        Ok(())
    } else {
        Err(ThreeDError::NonFinite)
    }
}

/// Surface/image texture material.
#[derive(Debug, Clone, Copy)]
pub struct TextureMaterial<'a> {
    /// Primary texture.
    pub light: &'a Texture,
    /// Optional light-facing alternative.
    pub dark: Option<&'a Texture>,
    /// Per-axis sampler behavior.
    pub sampler: SamplerPolicy,
    /// TexturedSurface discards zero-alpha samples; ImageMobject does not.
    pub discard_transparent: bool,
}

impl<'a> TextureMaterial<'a> {
    /// Image material: one texture, no zero-alpha discard.
    #[must_use]
    pub fn image(texture: &'a Texture) -> Self {
        Self {
            light: texture,
            dark: None,
            sampler: SamplerPolicy::default(),
            discard_transparent: false,
        }
    }

    /// Textured surface with optional dark-side texture.
    #[must_use]
    pub fn surface(light: &'a Texture, dark: Option<&'a Texture>) -> Self {
        Self {
            light,
            dark,
            sampler: SamplerPolicy::default(),
            discard_transparent: true,
        }
    }
}

/// What supplies a surface fragment's base color.
#[derive(Debug, Clone, Copy)]
pub enum SurfaceMaterial<'a> {
    /// Vertex RGBA, lit per vertex and Gouraud-interpolated.
    VertexColor,
    /// Perspective-correct texture sample, lit per fragment.
    Texture(TextureMaterial<'a>),
}

/// One surface draw in painter order.
#[derive(Debug, Clone, Copy)]
pub struct SurfaceDraw<'a> {
    /// Fixed mesh.
    pub mesh: &'a SurfaceMesh,
    /// Vertex or texture material.
    pub material: SurfaceMaterial<'a>,
    /// `(reflectiveness, gloss, shadow)`.
    pub shading: Vec3,
    /// Float camera/fixed-frame mix.
    pub is_fixed_in_frame: f64,
    /// Four world-space clip planes.
    pub clip_planes: [[f64; 4]; 4],
    /// Opt-in depth test/write.
    pub depth_test: bool,
}

impl<'a> SurfaceDraw<'a> {
    /// Reference Surface defaults.
    #[must_use]
    pub const fn new(mesh: &'a SurfaceMesh) -> Self {
        Self {
            mesh,
            material: SurfaceMaterial::VertexColor,
            shading: SURFACE_SHADING,
            is_fixed_in_frame: 0.0,
            clip_planes: [[0.0; 4]; 4],
            depth_test: true,
        }
    }

    /// Image defaults: unlit texture in painter order.
    #[must_use]
    pub const fn image(mesh: &'a SurfaceMesh, texture: &'a Texture) -> Self {
        Self {
            mesh,
            material: SurfaceMaterial::Texture(TextureMaterial {
                light: texture,
                dark: None,
                sampler: SamplerPolicy {
                    wrap_u: crate::texture::TextureWrap::Repeat,
                    wrap_v: crate::texture::TextureWrap::Repeat,
                },
                discard_transparent: false,
            }),
            shading: [0.0; 3],
            is_fixed_in_frame: 0.0,
            clip_planes: [[0.0; 4]; 4],
            depth_test: false,
        }
    }
}

/// A camera-facing true dot / glow dot.
#[derive(Debug, Clone, Copy)]
pub struct TrueDotDraw {
    /// World-space center.
    pub center: Vec3,
    /// Non-negative world-space radius. Zero draws nothing.
    pub radius: f64,
    /// Linear-light straight color.
    pub color: LinearRgba,
    /// Zero for TrueDot/DotCloud; two for GlowDot.
    pub glow_factor: f64,
    /// Silhouette anti-alias width in output pixels.
    pub anti_alias_width: f64,
    /// `(reflectiveness, gloss, shadow)`.
    pub shading: Vec3,
    /// Float camera/fixed-frame mix.
    pub is_fixed_in_frame: f64,
    /// Four world-space clip planes.
    pub clip_planes: [[f64; 4]; 4],
    /// Opt-in depth test/write.
    pub depth_test: bool,
}

/// One retained vector instance inserted into the shared 3D painter sequence.
///
/// Geometry and style remain owned by [`RenderPlan`]. Construction carries only
/// the painter-sequence instance index; [`ThreeDJob`] derives camera-clipped
/// rational fill and true-distance stroke data for the captured camera.
#[derive(Debug, Clone, Copy)]
pub struct VectorDraw<'a> {
    plan: &'a RenderPlan,
    instance: u32,
}

impl<'a> VectorDraw<'a> {
    /// Refer to one painter-ordered retained instance.
    #[must_use]
    pub const fn new(plan: &'a RenderPlan, instance: u32) -> Self {
        Self { plan, instance }
    }

    /// Retained instance index.
    #[must_use]
    pub const fn instance(self) -> u32 {
        self.instance
    }
}

impl TrueDotDraw {
    /// An unlit, hard-interior true dot.
    #[must_use]
    pub const fn new(center: Vec3, radius: f64, color: LinearRgba) -> Self {
        Self {
            center,
            radius,
            color,
            glow_factor: 0.0,
            anti_alias_width: TRUE_DOT_AA_WIDTH,
            shading: [0.0; 3],
            is_fixed_in_frame: 0.0,
            clip_planes: [[0.0; 4]; 4],
            depth_test: false,
        }
    }

    /// GlowDot's kept factor.
    #[must_use]
    pub const fn glow(center: Vec3, radius: f64, color: LinearRgba) -> Self {
        Self {
            glow_factor: GLOW_DOT_FACTOR,
            ..Self::new(center, radius, color)
        }
    }
}

/// One dot of a [`DotCloudDraw`]: what varies from dot to dot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CloudDot {
    /// World-space center.
    pub center: Vec3,
    /// Non-negative world-space radius. Zero draws nothing.
    pub radius: f64,
    /// Linear-light straight color.
    pub color: LinearRgba,
}

/// Many camera-facing dots as one draw (FrankenLife FL-033): in painter
/// order, the [`TrueDotDraw`] of each of its dots with the cloud's glow
/// factor, anti-alias width, shading and depth test, in the world
/// (`is_fixed_in_frame` zero) and cut by no plane
/// ([`DotCloudDraw::true_dot`]). A job draws a cloud exactly as it draws those
/// true dots in its place, on every route, byte for byte.
///
/// What differs is where the work is done. A job keeps the cloud's dots
/// borrowed rather than compiling them: it refuses their values as it would
/// refuse the true dots' (the first refused dot's error), and counts each dot
/// as a draw row (an empty cloud as one). Their triangle rows are counted
/// where they are made. The CPU route compiles the true dots when it renders,
/// with the job's other draws again, and refuses as the job of those draws
/// would. The Metal route compiles them when it derives its frame, on its host
/// threads, straight into the frame's tables, and draws the cloud as one draw
/// of its dots' triangles, each shaded with its dot's own slab: the rows and
/// slabs are the true dots' frame's scalar for scalar, and in every tile the
/// kernel meets the same triangles in the same order. No per-dot draw or row
/// is held between the job and the frame, and the frame bins, lists and
/// uploads one draw where the true dots' frame has one a dot.
///
/// Only a job draws a cloud: a retained projection (the retained frame
/// renderer's camera cache) refuses one as a mismatched layout
/// ([`ThreeDError::ProjectionMismatch`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DotCloudDraw<'a> {
    /// The dots, in painter order.
    pub dots: &'a [CloudDot],
    /// Zero for TrueDot/DotCloud; two for GlowDot.
    pub glow_factor: f64,
    /// Silhouette anti-alias width in output pixels.
    pub anti_alias_width: f64,
    /// `(reflectiveness, gloss, shadow)`.
    pub shading: Vec3,
    /// Opt-in depth test/write.
    pub depth_test: bool,
}

impl<'a> DotCloudDraw<'a> {
    /// Unlit, hard-interior dots, as [`TrueDotDraw::new`] draws each.
    #[must_use]
    pub const fn new(dots: &'a [CloudDot]) -> Self {
        Self {
            dots,
            glow_factor: 0.0,
            anti_alias_width: TRUE_DOT_AA_WIDTH,
            shading: [0.0; 3],
            depth_test: false,
        }
    }

    /// Glow dots, as [`TrueDotDraw::glow`] draws each.
    #[must_use]
    pub const fn glow(dots: &'a [CloudDot]) -> Self {
        Self {
            glow_factor: GLOW_DOT_FACTOR,
            ..Self::new(dots)
        }
    }

    /// The true dot `dot` stands for in this cloud.
    #[must_use]
    pub const fn true_dot(&self, dot: CloudDot) -> TrueDotDraw {
        TrueDotDraw {
            center: dot.center,
            radius: dot.radius,
            color: dot.color,
            glow_factor: self.glow_factor,
            anti_alias_width: self.anti_alias_width,
            shading: self.shading,
            is_fixed_in_frame: 0.0,
            clip_planes: [[0.0; 4]; 4],
            depth_test: self.depth_test,
        }
    }
}

/// One command in the 3D painter sequence.
#[derive(Debug, Clone, Copy)]
pub enum ThreeDDraw<'a> {
    /// Analytic fill/stroke from the retained vector IR.
    Vector(VectorDraw<'a>),
    /// Indexed surface/image triangles.
    Surface(SurfaceDraw<'a>),
    /// Camera-facing radial dot.
    TrueDot(TrueDotDraw),
    /// Many camera-facing radial dots as one command ([`DotCloudDraw`]).
    DotCloud(DotCloudDraw<'a>),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Attributes {
    pub(crate) world: Vec3,
    pub(crate) normal: Vec3,
    pub(crate) color: [f64; 4],
    pub(crate) uv: [f64; 2],
    pub(crate) opacity: f64,
}

impl Attributes {
    fn lerp(self, other: Self, alpha: f64) -> Self {
        let lerp = |a: f64, b: f64| a + (b - a) * alpha;
        let mut world = [0.0; 3];
        let mut normal = [0.0; 3];
        let mut color = [0.0; 4];
        let mut uv = [0.0; 2];
        for index in 0..3 {
            world[index] = lerp(self.world[index], other.world[index]);
            normal[index] = lerp(self.normal[index], other.normal[index]);
        }
        for (index, component) in color.iter_mut().enumerate() {
            *component = lerp(self.color[index], other.color[index]);
        }
        for (index, component) in uv.iter_mut().enumerate() {
            *component = lerp(self.uv[index], other.uv[index]);
        }
        Self {
            world,
            normal,
            color,
            uv,
            opacity: lerp(self.opacity, other.opacity),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct WorldVertex {
    attributes: Attributes,
}

#[derive(Debug, Clone, Copy)]
struct ProjectedVertex {
    attributes: Attributes,
    clip: [f64; 4],
}

impl ProjectedVertex {
    fn lerp(self, other: Self, alpha: f64) -> Self {
        let mut clip = [0.0; 4];
        for (index, component) in clip.iter_mut().enumerate() {
            *component = self.clip[index] + (other.clip[index] - self.clip[index]) * alpha;
        }
        Self {
            attributes: self.attributes.lerp(other.attributes, alpha),
            clip,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct RasterVertex {
    pub(crate) attributes: Attributes,
    pub(crate) screen: [f64; 2],
    pub(crate) inverse_w: f64,
    pub(crate) ndc_z: f64,
}

#[derive(Debug, Clone)]
pub(crate) struct RasterTriangle {
    pub(crate) vertices: [RasterVertex; 3],
    pub(crate) bounds: [f64; 4],
}

const PERSPECTIVE_VECTOR_TOLERANCE_PX: f64 = 1.0 / 256.0;

#[derive(Debug, Clone)]
struct ProjectedCurvePiece {
    screen: Segment,
    world: [Vec3; 3],
}

#[derive(Debug, Clone, Copy)]
struct CurvePosition {
    world: [Vec3; 3],
    t: f64,
    s: f64,
}

#[derive(Debug, Clone)]
struct PlanarGradientField {
    /// Station storage backing the [`GradientField`] view built on demand.
    points: Vec<[f64; 2]>,
    /// Station parameters, index-aligned with `points`.
    params: Vec<f64>,
    /// Explicit next-station edges for multiple contours.
    next: Vec<usize>,
    /// Boundary parameter at the far end of each explicit contour edge.
    edge_params: Vec<f64>,
    origin: Vec3,
    u: Vec3,
    v: Vec3,
}

#[derive(Debug, Clone)]
pub(crate) struct CompiledVector {
    fill: Vec<MonoPiece>,
    curves: Vec<ProjectedCurvePiece>,
    joins: Vec<crate::stroke::JoinWedge>,
    field: Option<PlanarGradientField>,
    style: Style,
    normal: Vec3,
    fill_plane: Option<[f64; 4]>,
    draws_fill: bool,
    draws_stroke: bool,
    /// Screen bins over `curves`, present for stroked vectors with many
    /// curves; `None` means every stroke sample scans every curve.
    bins: Option<CurveBins>,
}

/// Vectors with fewer curves scan them all; binning would cost more than it
/// saves.
const CURVE_BIN_MIN_CURVES: usize = 32;
/// Upper bound on bins per vector. The cell edge doubles until it fits.
const CURVE_BIN_MAX_CELLS: f64 = (1u64 << 22) as f64;
/// Upper bound on (curve, bin) memberships per vector. A vector over it is
/// left unbinned, as when the preparation budget cannot hold the bins.
const CURVE_BIN_MAX_ENTRIES: u64 = 1 << 24;

/// Screen-space bins over a compiled vector's curves.
///
/// A stroke sample takes the curve minimising distance minus projected
/// half-width. Scanning every curve per sample costs samples x curves, which a
/// single vector with tens of thousands of subpaths (a vector field's lines)
/// turns into hours. A sample instead visits the curves whose control box
/// meets the square of half-size `radius` around it. Every other curve then
/// has a stroke excess of at least half the AA ramp, so the visited minimum is
/// either the full scan's exact answer or proof that the sample is
/// uncovered. [`binned_stroke_nearest`] states the cases.
#[derive(Debug, Clone)]
struct CurveBins {
    /// Screen position of the first bin's corner: the viewport grown by
    /// `radius` on every side is the binned extent.
    origin: [f64; 2],
    /// Far corner of the binned extent.
    limit: [f64; 2],
    /// Bin edge in pixels.
    cell: f64,
    columns: u32,
    rows: u32,
    /// An upper bound on any curve's projected stroke half-width, plus half
    /// the AA ramp, plus rounding slack.
    radius: f64,
    /// Bin `b` holds `entries[starts[b]..starts[b + 1]]`, in curve order.
    starts: Vec<u32>,
    entries: Vec<u32>,
    /// Inclusive bin range `[x0, y0, x1, y1]` of each curve's control box;
    /// `x0 > x1` for a curve outside the binned extent.
    ranges: Vec<[u32; 4]>,
}

impl CurveBins {
    /// Bin coordinate of a screen position, clamped to the grid. Registration
    /// and queries share this one monotone map, so a query square meeting a
    /// control box always shares a bin with it, whatever the rounding.
    fn bin_of(&self, position: [f64; 2]) -> [u32; 2] {
        let axis = |value: f64, origin: f64, count: u32| -> u32 {
            let bin = ((value - origin) / self.cell).floor();
            if bin <= 0.0 {
                0
            } else if bin >= f64::from(count - 1) {
                count - 1
            } else {
                bin as u32
            }
        };
        [
            axis(position[0], self.origin[0], self.columns),
            axis(position[1], self.origin[1], self.rows),
        ]
    }
}

/// The AA ramp width [`crate::stroke::aa_coverage`] divides by.
fn aa_ramp_width(style: &Style) -> f64 {
    let aa = f64::from(style.anti_alias_width);
    if aa > 0.0 { aa } else { 1e-8 }
}

fn build_curve_bins(
    camera: &Camera,
    style: &Style,
    curves: &[ProjectedCurvePiece],
    budget: &mut PreparationBudget,
) -> Result<Option<CurveBins>, ThreeDError> {
    if !style.draws_stroke()
        || curves.len() < CURVE_BIN_MIN_CURVES
        || u32::try_from(curves.len()).is_err()
        || camera.pixel_width() == 0
        || camera.pixel_height() == 0
    {
        return Ok(None);
    }
    let mut reach = 0.0f64;
    let mut magnitude = 0.0f64;
    for curve in curves {
        // A stroke slab that can meet the projection horizon has no pixel
        // reach, and a non-finite control point has no box: scan instead.
        let Some(curve_reach) = perspective_stroke_reach_px(camera, style, curve.world) else {
            return Ok(None);
        };
        if !curve_reach.is_finite() {
            return Ok(None);
        }
        reach = reach.max(curve_reach);
        for point in [curve.screen.p0, curve.screen.p1, curve.screen.p2] {
            if !point.iter().all(|value| value.is_finite()) {
                return Ok(None);
            }
            magnitude = magnitude.max(point[0].abs()).max(point[1].abs());
        }
    }
    let width = f64::from(camera.pixel_width());
    let height = f64::from(camera.pixel_height());
    // Absorbs the rounding in the power-basis curve evaluation, the projected
    // width and the excess subtraction, all relative to coordinate magnitude.
    let slack = 1e-6 + 1e-9 * magnitude.max(width).max(height);
    let radius = reach + 0.5 * aa_ramp_width(style) + 4.0 * slack;
    let extent = [width + 2.0 * radius, height + 2.0 * radius];
    let mut cell = radius.max((extent[0] * extent[1] / (2.0 * curves.len() as f64)).sqrt());
    while (extent[0] / cell).ceil() * (extent[1] / cell).ceil() > CURVE_BIN_MAX_CELLS {
        cell *= 2.0;
    }
    let mut bins = CurveBins {
        origin: [-radius, -radius],
        limit: [width + radius, height + radius],
        cell,
        columns: ((extent[0] / cell).ceil() as u32).max(1),
        rows: ((extent[1] / cell).ceil() as u32).max(1),
        radius,
        starts: Vec::new(),
        entries: Vec::new(),
        ranges: Vec::new(),
    };
    let range_of = |curve: &ProjectedCurvePiece| -> [u32; 4] {
        let points = [curve.screen.p0, curve.screen.p1, curve.screen.p2];
        let low = [0, 1].map(|axis| points.iter().map(|p| p[axis]).fold(f64::INFINITY, f64::min));
        let high = [0, 1].map(|axis| {
            points
                .iter()
                .map(|p| p[axis])
                .fold(f64::NEG_INFINITY, f64::max)
        });
        if high[0] < bins.origin[0]
            || high[1] < bins.origin[1]
            || low[0] > bins.limit[0]
            || low[1] > bins.limit[1]
        {
            return [1, 1, 0, 0];
        }
        let first = bins.bin_of(low);
        let last = bins.bin_of(high);
        [first[0], first[1], last[0], last[1]]
    };
    let members = |range: [u32; 4]| -> u64 {
        if range[0] > range[2] {
            return 0;
        }
        u64::from(range[2] - range[0] + 1) * u64::from(range[3] - range[1] + 1)
    };
    // Size everything before charging the budget: charges are not refunded,
    // and bins that do not fit are skipped, never an error.
    let total: u64 = curves.iter().map(|curve| members(range_of(curve))).sum();
    let cells = bins.columns as usize * bins.rows as usize;
    let bytes = (cells as u64 + 1) * 4 + total * 4 + curves.len() as u64 * 16;
    if total > CURVE_BIN_MAX_ENTRIES || bytes > budget.remaining_buffer_rows::<u8>() as u64 {
        return Ok(None);
    }
    let mut starts = Vec::new();
    let mut entries = Vec::new();
    let mut ranges = Vec::new();
    budget.reserve_retained(&mut starts, "stroke curve bins", cells + 1)?;
    budget.reserve_retained(&mut entries, "stroke curve bin entries", total as usize)?;
    budget.reserve_retained(&mut ranges, "stroke curve bin ranges", curves.len())?;
    ranges.extend(curves.iter().map(range_of));
    // Counts, then prefix sums: starts[b] is where bin b begins.
    starts.resize(cells + 1, 0u32);
    for range in &ranges {
        for y in range[1]..=range[3] {
            for x in range[0]..=range[2] {
                starts[(y * bins.columns + x) as usize + 1] += 1;
            }
        }
    }
    for index in 0..cells {
        starts[index + 1] += starts[index];
    }
    // Place each curve, in curve order, using starts[b] as bin b's cursor;
    // the cursors finish at each bin's end, one slot right of its start.
    entries.resize(total as usize, 0u32);
    for (curve, range) in ranges.iter().enumerate() {
        for y in range[1]..=range[3] {
            for x in range[0]..=range[2] {
                let cursor = &mut starts[(y * bins.columns + x) as usize];
                entries[*cursor as usize] = curve as u32;
                *cursor += 1;
            }
        }
    }
    starts.copy_within(0..cells, 1);
    starts[0] = 0;
    bins.starts = starts;
    bins.entries = entries;
    bins.ranges = ranges;
    Ok(Some(bins))
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ProjectedShader<M> {
    Gouraud,
    Texture {
        material: M,
        shading: Vec3,
        light_position: Vec3,
        camera_position: Vec3,
    },
    Dot {
        center: Vec3,
        radius: f64,
        color: LinearRgba,
        glow_factor: f64,
        shading: Vec3,
        to_camera: Vec3,
        scaled_aa_width: f64,
        light_position: Vec3,
        camera_position: Vec3,
    },
}

pub(crate) type Shader<'a> = ProjectedShader<TextureMaterial<'a>>;

impl<M> ProjectedShader<M> {
    fn map_material<N>(self, map: impl FnOnce(M) -> N) -> ProjectedShader<N> {
        match self {
            Self::Gouraud => ProjectedShader::Gouraud,
            Self::Texture {
                material,
                shading,
                light_position,
                camera_position,
            } => ProjectedShader::Texture {
                material: map(material),
                shading,
                light_position,
                camera_position,
            },
            Self::Dot {
                center,
                radius,
                color,
                glow_factor,
                shading,
                to_camera,
                scaled_aa_width,
                light_position,
                camera_position,
            } => ProjectedShader::Dot {
                center,
                radius,
                color,
                glow_factor,
                shading,
                to_camera,
                scaled_aa_width,
                light_position,
                camera_position,
            },
        }
    }
}

/// Share the already-admitted vector allocation without copying its rows into
/// another allocation when a projection becomes owned or is rebound for replay.
#[derive(Clone)]
pub(crate) enum ProjectedRows<T> {
    Owned(Vec<T>),
    Shared(Arc<Vec<T>>),
    /// Rows `start..end` of a block a dot worker filled for many dots, in
    /// their order ([`compile_dots_ahead`]): one allocation for the block,
    /// not one a dot.
    Block {
        rows: Arc<Vec<T>>,
        start: u16,
        end: u16,
    },
}

// A draw row is charged at its size, so a block's range must not make the
// rows any larger than a Vec, including on 32-bit Wasm.
const _: () = assert!(
    std::mem::size_of::<ProjectedRows<RasterTriangle>>()
        == std::mem::size_of::<Vec<RasterTriangle>>()
);

impl<T> From<Vec<T>> for ProjectedRows<T> {
    fn from(rows: Vec<T>) -> Self {
        Self::Owned(rows)
    }
}

/// The rows, whoever holds them: a draw compiled into a block prints as the
/// same draw compiled into its own rows.
impl<T: std::fmt::Debug> std::fmt::Debug for ProjectedRows<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<T> ProjectedRows<T> {
    fn shared_owner_bytes(&self) -> u64 {
        match self {
            // A block's draw is charged the owner its rows would need on
            // their own, so no byte of the accounting depends on whether a
            // worker or the calling thread compiled them.
            Self::Owned(_) | Self::Block { .. } => {
                std::mem::size_of::<(Vec<T>, [usize; 2])>() as u64
            }
            Self::Shared(_) => 0,
        }
    }

    fn into_shared(self, budget: &mut PreparationBudget) -> Result<Self, ThreeDError> {
        match self {
            Self::Owned(rows) => {
                // The row allocation is already admitted. Account for its
                // shared owner and reference counts before adding ownership;
                // ordinary borrowed jobs keep their original Vec allocation.
                budget.charge_buffer::<(Vec<T>, [usize; 2])>("shared projection owners", 1)?;
                Ok(Self::Shared(Arc::new(rows)))
            }
            // Already shared; charged as an owned draw is (above).
            block @ Self::Block { .. } => {
                budget.charge_buffer::<(Vec<T>, [usize; 2])>("shared projection owners", 1)?;
                Ok(block)
            }
            shared @ Self::Shared(_) => Ok(shared),
        }
    }
}

impl<T> std::ops::Deref for ProjectedRows<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        match self {
            Self::Owned(rows) => rows,
            Self::Shared(rows) => rows,
            Self::Block { rows, start, end } => &rows[*start as usize..*end as usize],
        }
    }
}

impl<'a, T> IntoIterator for &'a ProjectedRows<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ProjectedDraw<M> {
    pub(crate) primitive: ProjectedPrimitive<M>,
    pub(crate) depth_test: bool,
    pub(crate) bounds: Option<[f64; 4]>,
}

pub(crate) type CompiledDraw<'a> = ProjectedDraw<TextureMaterial<'a>>;

impl<M> ProjectedDraw<M> {
    fn shared_owner_bytes(&self) -> u64 {
        match &self.primitive {
            ProjectedPrimitive::Triangles { triangles, .. } => triangles.shared_owner_bytes(),
            ProjectedPrimitive::Vector(vector) => vector.0.shared_owner_bytes(),
            ProjectedPrimitive::DotCloud { .. } => 0,
        }
    }

    fn share_rows(mut self, budget: &mut PreparationBudget) -> Result<Self, ThreeDError> {
        self.primitive = match self.primitive {
            ProjectedPrimitive::Triangles { triangles, shader } => ProjectedPrimitive::Triangles {
                triangles: triangles.into_shared(budget)?,
                shader,
            },
            ProjectedPrimitive::Vector(vector) => {
                ProjectedPrimitive::Vector(CompiledVectorSlot(vector.0.into_shared(budget)?))
            }
            ProjectedPrimitive::DotCloud { cloud } => ProjectedPrimitive::DotCloud { cloud },
        };
        Ok(self)
    }

    fn map_material<N>(self, map: impl FnOnce(M) -> N) -> ProjectedDraw<N> {
        ProjectedDraw {
            primitive: match self.primitive {
                ProjectedPrimitive::Triangles { triangles, shader } => {
                    ProjectedPrimitive::Triangles {
                        triangles,
                        shader: shader.map_material(map),
                    }
                }
                ProjectedPrimitive::Vector(vector) => ProjectedPrimitive::Vector(vector),
                ProjectedPrimitive::DotCloud { cloud } => ProjectedPrimitive::DotCloud { cloud },
            },
            depth_test: self.depth_test,
            bounds: self.bounds,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CompiledVectorSlot(ProjectedRows<CompiledVector>);

impl CompiledVectorSlot {
    fn get(&self) -> &CompiledVector {
        self.0
            .first()
            .expect("a published vector slot contains exactly one row")
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ProjectedPrimitive<M> {
    Triangles {
        triangles: ProjectedRows<RasterTriangle>,
        shader: ProjectedShader<M>,
    },
    Vector(CompiledVectorSlot),
    /// A [`DotCloudDraw`], its dots validated and not compiled: the job's
    /// cloud `cloud` (in the job's `clouds`). It holds no rows and has no
    /// bounds. Only a job holds one: a retained projection refuses a cloud.
    DotCloud {
        cloud: usize,
    },
}

pub(crate) type CompiledPrimitive<'a> = ProjectedPrimitive<TextureMaterial<'a>>;

/// Small scenes are cheaper to scan; large scenes visit only the commands
/// whose already-conservative screen bounds meet the current fine tile.
const DRAW_BIN_MIN_DRAWS: usize = 32;
/// Keep the direct slice loop for dots, images, and other tiny triangle lists.
const TRIANGLE_BIN_MIN_TRIANGLES: usize = 32;
const DRAW_BIN_MAX_CELLS: u64 = 1 << 22;
const DRAW_BIN_MAX_ENTRIES: u64 = 1 << 24;

/// Immutable CSR lists in original source order. Commands cover the viewport;
/// triangle lists cover only their owning draw's tile rectangle. Both the AA
/// boundary and color/depth passes consume the same original indices.
#[derive(Debug)]
struct TileBoundsBins {
    origin: [u32; 2],
    columns: u32,
    rows: u32,
    starts: Vec<u32>,
    entries: Vec<u32>,
}

impl TileBoundsBins {
    fn indices(&self, column: u32, row: u32) -> &[u32] {
        let Some(column) = column.checked_sub(self.origin[0]) else {
            return &[];
        };
        let Some(row) = row.checked_sub(self.origin[1]) else {
            return &[];
        };
        if column >= self.columns || row >= self.rows {
            return &[];
        }
        let cell = row as usize * self.columns as usize + column as usize;
        &self.entries[self.starts[cell] as usize..self.starts[cell + 1] as usize]
    }
}

#[derive(Clone)]
enum TileDrawIndices<'a> {
    Binned(std::slice::Iter<'a, u32>),
    All(std::ops::Range<usize>),
}

impl Iterator for TileDrawIndices<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Binned(indices) => indices.next().map(|&index| index as usize),
            Self::All(indices) => indices.next(),
        }
    }
}

/// Optional acceleration cannot turn an otherwise admitted scene into an
/// error. All sizes are checked before allocating or charging the budget;
/// dense scenes, enormous schedules, allocation refusal, or insufficient
/// headroom retain the exact full-scan kernel.
fn build_tile_draw_bins<M>(
    draws: &[ProjectedDraw<M>],
    viewport: (u32, u32),
    tile: u32,
    budget: &mut PreparationBudget,
) -> Option<Arc<TileBoundsBins>> {
    if draws.len() < DRAW_BIN_MIN_DRAWS || viewport.0 == 0 || viewport.1 == 0 {
        return None;
    }
    let tile = tile.max(1);
    build_tile_bounds_bins(
        draws.iter().map(|draw| draw.bounds),
        viewport,
        tile,
        [
            0,
            0,
            viewport.0.div_ceil(tile) - 1,
            viewport.1.div_ceil(tile) - 1,
        ],
        projection_owner_bytes(draws)?,
        budget,
    )
}

/// Mandatory overhead of turning a borrowed job into an owned projection.
/// Optional indexes always leave this headroom available.
fn projection_owner_bytes<M>(draws: &[ProjectedDraw<M>]) -> Option<u64> {
    draws.iter().try_fold(
        (draws.len() as u64).checked_mul(std::mem::size_of::<ProjectedDraw<()>>() as u64)?,
        |total, draw| total.checked_add(draw.shared_owner_bytes()),
    )
}

/// Build a stable CSR list from either draw or triangle screen bounds. The
/// same inclusive tile range and admission limits govern both granularities.
fn build_tile_bounds_bins<I>(
    bounds: I,
    viewport: (u32, u32),
    tile: u32,
    tile_bounds: [u32; 4],
    ownership_bytes: u64,
    budget: &mut PreparationBudget,
) -> Option<Arc<TileBoundsBins>>
where
    I: ExactSizeIterator<Item = Option<[f64; 4]>> + Clone,
{
    let items = bounds.len();
    if items == 0 || u32::try_from(items).is_err() || viewport.0 == 0 || viewport.1 == 0 {
        return None;
    }
    let tile = tile.max(1);
    let columns = tile_bounds[2].checked_sub(tile_bounds[0])?.checked_add(1)?;
    let rows = tile_bounds[3].checked_sub(tile_bounds[1])?.checked_add(1)?;
    let cells = u64::from(columns) * u64::from(rows);
    if cells > DRAW_BIN_MAX_CELLS {
        return None;
    }
    let span = |bound| -> Option<[u32; 4]> {
        let [x0, y0, x1, y1] = tile_span(bound, viewport, tile)?;
        let x0 = x0.max(tile_bounds[0]);
        let y0 = y0.max(tile_bounds[1]);
        let x1 = x1.min(tile_bounds[2]);
        let y1 = y1.min(tile_bounds[3]);
        if x0 > x1 || y0 > y1 {
            return None;
        }
        Some([
            x0 - tile_bounds[0],
            y0 - tile_bounds[1],
            x1 - tile_bounds[0],
            y1 - tile_bounds[1],
        ])
    };
    let mut total = 0u64;
    for bound in bounds.clone() {
        if let Some(bounds) = bound
            && (!bounds.iter().all(|value| value.is_finite())
                || bounds[0] > bounds[2]
                || bounds[1] > bounds[3])
        {
            return None;
        }
        let members = span(bound).map_or(0, |[x0, y0, x1, y1]| {
            u64::from(x1 - x0 + 1) * u64::from(y1 - y0 + 1)
        });
        total = total.checked_add(members)?;
        if total > DRAW_BIN_MAX_ENTRIES {
            return None;
        }
    }
    // Counting and inserting memberships, prefix scans, and allocation must
    // earn a substantial reduction in the repeated raster walks. Require at
    // least half the full-scan visits to disappear before allocating an index.
    // Triangle baselines already reject tiles outside the owning draw, so
    // their local grid counts only visits the existing path actually makes.
    // Divide the baseline to avoid overflow and handle odd totals exactly.
    let full_scan_visits = cells.checked_mul(items as u64)?;
    if total > full_scan_visits / 2 {
        return None;
    }
    let bytes = cells
        .checked_add(1)?
        .checked_add(total)?
        .checked_mul(std::mem::size_of::<u32>() as u64)?
        .checked_add(std::mem::size_of::<(TileBoundsBins, [usize; 2])>() as u64)?;
    let working_bytes = budget.working_bytes.checked_add(bytes)?;
    if working_bytes.checked_add(ownership_bytes)? > budget.limits.max_working_bytes {
        return None;
    }
    let cells = usize::try_from(cells).ok()?;
    let total = usize::try_from(total).ok()?;
    let mut starts = Vec::new();
    let mut entries = Vec::new();
    starts.try_reserve_exact(cells + 1).ok()?;
    entries.try_reserve_exact(total).ok()?;
    starts.resize(cells + 1, 0u32);
    entries.resize(total, 0u32);
    for bound in bounds.clone() {
        if let Some([x0, y0, x1, y1]) = span(bound) {
            for row in y0..=y1 {
                for column in x0..=x1 {
                    starts[row as usize * columns as usize + column as usize + 1] += 1;
                }
            }
        }
    }
    for cell in 0..cells {
        starts[cell + 1] += starts[cell];
    }
    // Ascending source indices preserve both painter and depth-test order.
    // Use starts as insertion cursors, then restore their original positions.
    for (index, bound) in bounds.enumerate() {
        if let Some([x0, y0, x1, y1]) = span(bound) {
            for row in y0..=y1 {
                for column in x0..=x1 {
                    let cursor = &mut starts[row as usize * columns as usize + column as usize];
                    entries[*cursor as usize] = index as u32;
                    *cursor += 1;
                }
            }
        }
    }
    starts.copy_within(0..cells, 1);
    starts[0] = 0;
    budget.working_bytes = working_bytes;
    Some(Arc::new(TileBoundsBins {
        origin: [tile_bounds[0], tile_bounds[1]],
        columns,
        rows,
        starts,
        entries,
    }))
}

#[derive(Debug)]
struct DrawTriangleBins {
    draw: usize,
    tiles: Arc<TileBoundsBins>,
}

/// Only large, successfully indexed triangle lists get a row here. Keeping
/// this sparse side table outside ProjectedDraw leaves the ordinary draw and
/// triangle IR unchanged, including the Metal executor's view of those rows.
#[derive(Debug)]
struct TriangleTileBins {
    draws: Vec<DrawTriangleBins>,
}

impl TriangleTileBins {
    fn for_draw(&self, draw: usize) -> Option<&TileBoundsBins> {
        self.draws
            .binary_search_by_key(&draw, |row| row.draw)
            .ok()
            .map(|index| self.draws[index].tiles.as_ref())
    }
}

fn build_triangle_tile_bins<M>(
    draws: &[ProjectedDraw<M>],
    viewport: (u32, u32),
    tile: u32,
    budget: &mut PreparationBudget,
) -> Option<Arc<TriangleTileBins>> {
    if viewport.0 == 0 || viewport.1 == 0 {
        return None;
    }
    let eligible = draws
        .iter()
        .filter(|draw| {
            matches!(&draw.primitive, ProjectedPrimitive::Triangles { triangles, .. }
                if triangles.len() >= TRIANGLE_BIN_MIN_TRIANGLES
                    && tile_span_count(draw.bounds, viewport, tile) > 1)
        })
        .count();
    if eligible == 0 {
        return None;
    }
    let ownership_bytes = projection_owner_bytes(draws)?;
    let table_bytes = (eligible as u64)
        .checked_mul(std::mem::size_of::<DrawTriangleBins>() as u64)?
        .checked_add(std::mem::size_of::<(TriangleTileBins, [usize; 2])>() as u64)?;
    let working_bytes = budget.working_bytes.checked_add(table_bytes)?;
    if working_bytes.checked_add(ownership_bytes)? > budget.limits.max_working_bytes {
        return None;
    }
    let mut indexed = Vec::new();
    indexed.try_reserve_exact(eligible).ok()?;
    let mut index_budget = PreparationBudget::new(budget.limits);
    index_budget.working_bytes = working_bytes;
    for (draw, source) in draws.iter().enumerate() {
        let ProjectedPrimitive::Triangles { triangles, .. } = &source.primitive else {
            continue;
        };
        if triangles.len() < TRIANGLE_BIN_MIN_TRIANGLES {
            continue;
        }
        let Some(tile_bounds) = tile_span(source.bounds, viewport, tile) else {
            continue;
        };
        if tile_bounds[0] == tile_bounds[2] && tile_bounds[1] == tile_bounds[3] {
            continue;
        }
        if let Some(tiles) = build_tile_bounds_bins(
            triangles.iter().map(|triangle| Some(triangle.bounds)),
            viewport,
            tile,
            tile_bounds,
            ownership_bytes,
            &mut index_budget,
        ) {
            indexed.push(DrawTriangleBins { draw, tiles });
        }
    }
    if indexed.is_empty() {
        return None;
    }
    budget.working_bytes = index_budget.working_bytes;
    Some(Arc::new(TriangleTileBins { draws: indexed }))
}

/// Texture-independent, owned projection of one immutable scene capture.
///
/// Texture references are bound only for the duration of a raster call. The
/// retained caller owns and validates the matching world resources and vector
/// plan, so neither self-references nor copies of decoded texture pixels are
/// needed. Only one such projection is cached by each retained renderer;
/// frozen captures keep their own shared ownership until their permit expires.
#[derive(Debug)]
pub(crate) struct PreparedThreeDProjection {
    camera: Camera,
    draws: Vec<ProjectedDraw<()>>,
    draw_bins: Option<Arc<TileBoundsBins>>,
    triangle_bins: Option<Arc<TriangleTileBins>>,
    tiling: Tiling,
    sample_grid: u32,
    preparation_bytes: u64,
    preparation_limits: ThreeDPreparationLimits,
    scratch_pool: Arc<TileScratchPool>,
    preparation_stats: CameraProjectionStats,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CameraBandLayout {
    pub(crate) stride: usize,
    pub(crate) band_rows: usize,
    pub(crate) height: usize,
}

impl PreparedThreeDProjection {
    pub(crate) fn engine_identity(&self) -> EngineIdentity {
        self.scratch_pool.identity
    }

    pub(crate) fn with_identity(mut self, identity: EngineIdentity) -> Result<Self, ThreeDError> {
        validate_cpu_identity(identity)?;
        if self.engine_identity() != identity {
            self.scratch_pool = Arc::new(TileScratchPool::with_identity(identity));
        }
        Ok(self)
    }

    pub(crate) fn camera(&self) -> &Camera {
        &self.camera
    }

    pub(crate) fn tiling(&self) -> Tiling {
        self.tiling
    }

    /// Exactly the painter sequence that render_tile can read for this tile.
    /// Binning is only an acceleration: the same conservative bound rejection
    /// remains in both paths, including when bin admission falls back to a scan.
    pub(crate) fn tile_draws(
        &self,
        rectangle: [u32; 4],
    ) -> impl Iterator<Item = usize> + Clone + '_ {
        let edge = self.tiling.fine_tile.max(1);
        let indices = match self.draw_bins.as_deref() {
            Some(bins) => TileDrawIndices::Binned(
                bins.indices(rectangle[0] / edge, rectangle[1] / edge)
                    .iter(),
            ),
            None => TileDrawIndices::All(0..self.draws.len()),
        };
        indices.filter(move |&index| bounds_intersect(self.draws[index].bounds, rectangle))
    }

    pub(crate) fn prepare_owned_bands(
        &self,
        threads: usize,
        destination: &FrameBuffer,
    ) -> Result<CameraBandLayout, FrameError> {
        if destination.layout().format() != PixelFormat::Rgba16F {
            return Err(FrameError::FormatMismatch {
                expected: "Rgba16F raw frame",
                got: destination.layout().format(),
            });
        }
        if destination.layout().width() != self.camera.pixel_width()
            || destination.layout().height() != self.camera.pixel_height()
        {
            return Err(FrameError::DimensionMismatch);
        }
        let width = usize::try_from(self.camera.pixel_width()).map_err(|_| FrameError::TooLarge)?;
        let height =
            usize::try_from(self.camera.pixel_height()).map_err(|_| FrameError::TooLarge)?;
        let tile = self.tiling.fine_tile.max(1) as usize;
        let band_rows = tile.min(height.max(1));
        let scratch_pixels = tile
            .min(width.max(1))
            .checked_mul(band_rows)
            .ok_or(FrameError::TooLarge)?;
        let stride = width.checked_mul(8).ok_or(FrameError::TooLarge)?;
        self.scratch_pool.begin_frame();
        self.scratch_pool
            .prepare(scratch_pixels, self.sample_grid, threads.max(1))?;
        Ok(CameraBandLayout {
            stride,
            band_rows,
            height,
        })
    }

    pub(crate) fn render_owned_bands<'texture>(
        &self,
        bands: &[Mutex<Vec<u8>>],
        next: &AtomicUsize,
        stride: usize,
        cache: Option<&crate::PixelTileCache>,
        material: impl Fn(usize) -> TextureMaterial<'texture> + Copy,
    ) {
        let raster = RasterPass {
            camera: &self.camera,
            draws: &self.draws,
            draw_bins: self.draw_bins.as_deref(),
            triangle_bins: self.triangle_bins.as_deref(),
            tiling: self.tiling,
            sample_grid: self.sample_grid,
        };
        let mut scratch = self.scratch_pool.checkout();
        loop {
            let band = next.fetch_add(1, Ordering::Relaxed);
            let Some(bytes) = bands.get(band) else { break };
            let mut bytes = bytes.lock().unwrap_or_else(PoisonError::into_inner);
            raster.render_band(
                &mut scratch,
                band,
                &mut bytes,
                stride,
                cache,
                |index, ()| material(index),
            );
        }
    }

    /// Inline cached rasterization uses the caller's surface directly. Scratch
    /// admission and destination validation have already run in prepare_owned_bands.
    pub(crate) fn render_cached_into<'texture>(
        &self,
        destination: &mut FrameBuffer,
        cache: &crate::PixelTileCache,
        material: impl Fn(usize) -> TextureMaterial<'texture> + Copy,
    ) {
        let raster = RasterPass {
            camera: &self.camera,
            draws: &self.draws,
            draw_bins: self.draw_bins.as_deref(),
            triangle_bins: self.triangle_bins.as_deref(),
            tiling: self.tiling,
            sample_grid: self.sample_grid,
        };
        let stride = destination.layout().stride(0);
        let rows = (self.tiling.fine_tile.max(1) as usize)
            .min(destination.layout().height().max(1) as usize);
        let mut scratch = self.scratch_pool.checkout();
        for (band, bytes) in destination
            .plane_mut(0)
            .chunks_mut(stride * rows)
            .enumerate()
        {
            raster.render_band(
                &mut scratch,
                band,
                bytes,
                stride,
                Some(cache),
                |index, ()| material(index),
            );
        }
    }

    /// Revisions alone cannot identify cameras created by separate callers.
    /// Compare the complete value, then distinguish signed-zero inputs that
    /// ordinary float equality treats as equal but raster arithmetic may read.
    pub(crate) fn matches_camera(&self, camera: &Camera) -> bool {
        same_projection_camera(&self.camera, camera)
    }

    /// Bind the exact immutable resources used to compile this projection.
    /// The retained owner checks world/plan allocation identities before reuse;
    /// this boundary additionally refuses a changed camera or material layout.
    pub(crate) fn bind<'a>(
        &self,
        camera: &'a Camera,
        draws: &[ThreeDDraw<'a>],
    ) -> Result<ThreeDJob<'a>, ThreeDError> {
        if !self.matches_camera(camera) || self.draws.len() != draws.len() {
            return Err(ThreeDError::ProjectionMismatch);
        }
        // These binding rows replace the original compiled draw rows already
        // included in preparation_bytes. Geometry remains shared, and the
        // configured draw/byte ceilings were checked before publication.
        let mut compiled = Vec::new();
        compiled.try_reserve_exact(draws.len()).map_err(|_| {
            ThreeDError::PreparationAllocationFailed {
                resource: "projection binding rows",
                requested: draws.len() as u64,
            }
        })?;
        for (projected, draw) in self.draws.iter().zip(draws) {
            let material = match (&projected.primitive, draw) {
                (ProjectedPrimitive::Vector(_), ThreeDDraw::Vector(_))
                | (
                    ProjectedPrimitive::Triangles {
                        shader: ProjectedShader::Dot { .. },
                        ..
                    },
                    ThreeDDraw::TrueDot(_),
                )
                | (
                    ProjectedPrimitive::Triangles {
                        shader: ProjectedShader::Gouraud,
                        ..
                    },
                    ThreeDDraw::Surface(SurfaceDraw {
                        material: SurfaceMaterial::VertexColor,
                        ..
                    }),
                ) => None,
                (
                    ProjectedPrimitive::Triangles {
                        shader: ProjectedShader::Texture { .. },
                        ..
                    },
                    ThreeDDraw::Surface(SurfaceDraw {
                        material: SurfaceMaterial::Texture(material),
                        ..
                    }),
                ) => Some(*material),
                _ => return Err(ThreeDError::ProjectionMismatch),
            };
            compiled.push(
                projected
                    .clone()
                    .map_material(|()| material.expect("validated texture projection binding")),
            );
        }
        Ok(ThreeDJob {
            camera,
            draws: compiled,
            draw_bins: self.draw_bins.clone(),
            triangle_bins: self.triangle_bins.clone(),
            tiling: self.tiling,
            sample_grid: self.sample_grid,
            camera_revision: camera.revision(),
            preparation_bytes: self.preparation_bytes,
            preparation_limits: self.preparation_limits,
            scratch_pool: Arc::clone(&self.scratch_pool),
            bloom: None,
            threads: 1,
            clouds: Vec::new(),
            source: Vec::new(),
        })
    }
}

pub(crate) fn same_projection_camera(before: &Camera, after: &Camera) -> bool {
    before == after
        && before.frame().center().map(f64::to_bits) == after.frame().center().map(f64::to_bits)
        && before.frame().shape().map(f64::to_bits) == after.frame().shape().map(f64::to_bits)
        && before.frame().orientation().map(f64::to_bits)
            == after.frame().orientation().map(f64::to_bits)
        && before.frame().field_of_view().to_bits() == after.frame().field_of_view().to_bits()
        && rgba_array(before.background()).map(f64::to_bits)
            == rgba_array(after.background()).map(f64::to_bits)
        && before.max_allowable_norm().to_bits() == after.max_allowable_norm().to_bits()
        && before.light_source_position().map(f64::to_bits)
            == after.light_source_position().map(f64::to_bits)
}

/// Camera-bound, clipped, tiled 3D frame.
#[derive(Debug)]
pub struct ThreeDJob<'a> {
    camera: &'a Camera,
    draws: Vec<CompiledDraw<'a>>,
    draw_bins: Option<Arc<TileBoundsBins>>,
    triangle_bins: Option<Arc<TriangleTileBins>>,
    tiling: Tiling,
    sample_grid: u32,
    camera_revision: u64,
    preparation_bytes: u64,
    preparation_limits: ThreeDPreparationLimits,
    scratch_pool: Arc<TileScratchPool>,
    /// Applied to the raw frame after the raster, on every route.
    bloom: Option<Bloom>,
    /// The threads the job was prepared on ([`ThreeDJob::preparation_threads`]).
    threads: usize,
    /// The job's [`ThreeDDraw::DotCloud`]s, in painter order: a cloud's
    /// command names its index here.
    clouds: Vec<DotCloudDraw<'a>>,
    /// The draws the job was made from, kept only when it has a cloud, for
    /// the job with the clouds' true dots ([`ThreeDJob::with_true_dots`]).
    source: Vec<ThreeDDraw<'a>>,
}

impl<'a> ThreeDJob<'a> {
    /// Select the existing CPU compositing policy over this camera-bound IR.
    ///
    /// Geometry, projection, lighting, clipping and depth remain shared f64/f32
    /// semantics. Certified retains its original f64 accumulator; fast CPU
    /// uses f32 RGBA scratch, blending and fixed-order sample resolve, with the
    /// same scalar/build-tier kernels as planar frames. Changing identity
    /// retires arithmetic-specific scratch but keeps the compiled geometry.
    ///
    /// # Errors
    /// Refuses annex identities and a renderer version other than this build.
    pub fn with_identity(mut self, identity: EngineIdentity) -> Result<Self, ThreeDError> {
        validate_cpu_identity(identity)?;
        if self.engine_identity() != identity {
            self.scratch_pool = Arc::new(TileScratchPool::with_identity(identity));
        }
        Ok(self)
    }

    /// Arithmetic policy frozen into this job and any retained projection.
    #[must_use]
    pub fn engine_identity(&self) -> EngineIdentity {
        self.scratch_pool.identity
    }

    /// Compile painter-ordered primitives against one immutable camera.
    pub fn new(
        camera: &'a Camera,
        draws: &[ThreeDDraw<'a>],
        tiling: Tiling,
    ) -> Result<Self, ThreeDError> {
        Self::new_with_limits(camera, draws, tiling, ThreeDPreparationLimits::default())
    }

    /// Compile painter-ordered primitives under explicit aggregate limits.
    ///
    /// Every retained output buffer is admitted and reserved before its rows
    /// are appended. Failure therefore returns a typed error without publishing
    /// a partial job; successful compilation preserves the same painter order
    /// and arithmetic as [`ThreeDJob::new`].
    pub fn new_with_limits(
        camera: &'a Camera,
        draws: &[ThreeDDraw<'a>],
        tiling: Tiling,
        limits: ThreeDPreparationLimits,
    ) -> Result<Self, ThreeDError> {
        Self::new_with_threads(camera, draws, tiling, limits, 1)
    }

    /// [`ThreeDJob::new_with_limits`], with up to `threads` threads compiling
    /// long runs of [`ThreeDDraw::TrueDot`]s.
    ///
    /// The job, its rows, its preparation accounting and any error are
    /// exactly those of [`ThreeDJob::new_with_limits`]. A run's dots are
    /// compiled ahead on worker threads, each within its share of the
    /// raster-triangle rows the limits still admit, and then admitted one row
    /// at a time in painter order, as the sequential compile admits them. A
    /// dot not compiled ahead (it failed, or its worker's share ran out) is
    /// compiled where the sequential compile meets it, after the dots
    /// compiled ahead behind it are dropped. The rows held therefore never
    /// exceed what the limits admit.
    pub fn new_with_threads(
        camera: &'a Camera,
        draws: &[ThreeDDraw<'a>],
        tiling: Tiling,
        limits: ThreeDPreparationLimits,
        threads: usize,
    ) -> Result<Self, ThreeDError> {
        let threads = crate::effective_threads(threads).max(1);
        let mut budget = PreparationBudget::new(limits);
        let mut compiled = Vec::new();
        budget.reserve_rows(&mut compiled, PreparationRows::Draws, draws.len())?;
        let mut clouds = Vec::new();
        compile_draws(
            camera,
            draws,
            &mut budget,
            &mut compiled,
            &mut clouds,
            threads,
        )?;
        let mut source = Vec::new();
        if !clouds.is_empty() {
            budget.reserve_retained(&mut source, "dot cloud job draws", draws.len())?;
            source.extend_from_slice(draws);
        }
        let sample_grid = match camera.edge_sample_limit() {
            EdgeSampleLimit::Native => 1,
            EdgeSampleLimit::TwoByTwo => 2,
            EdgeSampleLimit::FourByFour => 4,
        };
        let draw_bins = build_tile_draw_bins(
            &compiled,
            camera.pixel_shape(),
            tiling.fine_tile,
            &mut budget,
        );
        let triangle_bins = build_triangle_tile_bins(
            &compiled,
            camera.pixel_shape(),
            tiling.fine_tile,
            &mut budget,
        );
        Ok(Self {
            camera,
            draws: compiled,
            draw_bins,
            triangle_bins,
            tiling,
            sample_grid,
            camera_revision: camera.revision(),
            preparation_bytes: budget.working_bytes,
            preparation_limits: limits,
            scratch_pool: Arc::new(TileScratchPool::new()),
            bloom: None,
            threads,
            clouds,
            source,
        })
    }

    /// The job's [`ThreeDDraw::DotCloud`]s, in painter order: a cloud's
    /// command names its index here.
    #[cfg(feature = "metal")]
    pub(crate) fn clouds(&self) -> &[DotCloudDraw<'a>] {
        &self.clouds
    }

    /// The limits the job was prepared under.
    #[cfg(feature = "metal")]
    pub(crate) const fn preparation_limits(&self) -> ThreeDPreparationLimits {
        self.preparation_limits
    }

    /// The job of the same draws with each [`ThreeDDraw::DotCloud`] replaced
    /// by its true dots ([`DotCloudDraw::true_dot`]), in its place: what
    /// [`ThreeDJob::new_with_threads`] makes of them on this job's camera,
    /// tiling, limits and threads, with this job's arithmetic identity and no
    /// bloom. A job without a cloud is not asked for it.
    ///
    /// # Errors
    /// As [`ThreeDJob::new_with_threads`] on those draws. Their validation
    /// was this job's, so only their rows' limits and allocation can refuse.
    fn with_true_dots(&self) -> Result<Self, ThreeDError> {
        let dots = self
            .clouds
            .iter()
            .try_fold(self.source.len(), |count, cloud| {
                count.checked_add(cloud.dots.len())
            })
            .ok_or(ThreeDError::PreparationSizeOverflow {
                resource: "dot cloud true dots",
            })?;
        let mut draws = Vec::new();
        draws
            .try_reserve_exact(dots)
            .map_err(|_| ThreeDError::PreparationAllocationFailed {
                resource: "dot cloud true dots",
                requested: u64::try_from(dots).unwrap_or(u64::MAX),
            })?;
        for &draw in &self.source {
            match draw {
                ThreeDDraw::DotCloud(cloud) => draws.extend(
                    cloud
                        .dots
                        .iter()
                        .map(|&dot| ThreeDDraw::TrueDot(cloud.true_dot(dot))),
                ),
                other => draws.push(other),
            }
        }
        let mut job = Self::new_with_threads(
            self.camera,
            &draws,
            self.tiling,
            self.preparation_limits,
            self.threads,
        )?;
        job.scratch_pool = Arc::clone(&self.scratch_pool);
        Ok(job)
    }

    /// The threads the job was prepared on: the `threads` of
    /// [`ThreeDJob::new_with_threads`] (one for [`ThreeDJob::new`],
    /// [`ThreeDJob::new_with_limits`] and a job bound from a prepared
    /// projection), at least one. A route may use as many
    /// for its own host preparation of the frame; the bytes do not depend on
    /// it.
    #[must_use]
    pub const fn preparation_threads(&self) -> usize {
        self.threads
    }

    /// Bloom the frame after its raster ([`Bloom`]): the CPU route in
    /// [`ThreeDJob::render_into`], the Metal route on the device, with the
    /// same bits. It holds [`Bloom::scratch_bytes`] while it runs, outside
    /// the preparation limits, which bound the job's rows.
    #[must_use]
    pub fn with_bloom(mut self, bloom: Bloom) -> Self {
        self.bloom = Some(bloom);
        self
    }

    /// The bloom the frame gets, if any.
    #[must_use]
    pub const fn bloom(&self) -> Option<&Bloom> {
        self.bloom.as_ref()
    }

    /// Freeze the projected rows without retaining any borrowed texture.
    ///
    /// # Errors
    /// [`ThreeDError::ProjectionMismatch`] for a job with a cloud: a retained
    /// projection holds none ([`DotCloudDraw`]).
    pub(crate) fn into_projection(self) -> Result<PreparedThreeDProjection, ThreeDError> {
        if !self.clouds.is_empty() {
            return Err(ThreeDError::ProjectionMismatch);
        }
        let mut budget = PreparationBudget::new(self.preparation_limits);
        budget.working_bytes = self.preparation_bytes;
        let mut draws = Vec::new();
        budget.reserve_retained(&mut draws, "retained projection rows", self.draws.len())?;
        for draw in self.draws {
            draws.push(draw.share_rows(&mut budget)?.map_material(|_| ()));
        }
        let preparation_stats = CameraProjectionStats {
            compiled_draws: draws.len(),
            reused_draws: 0,
        };
        Ok(PreparedThreeDProjection {
            camera: self.camera.clone(),
            draws,
            draw_bins: self.draw_bins,
            triangle_bins: self.triangle_bins,
            tiling: self.tiling,
            sample_grid: self.sample_grid,
            preparation_bytes: budget.working_bytes,
            preparation_limits: self.preparation_limits,
            scratch_pool: self.scratch_pool,
            preparation_stats,
        })
    }

    /// Number of painter-sequence commands, including clipped-empty draws. A
    /// cloud ([`DotCloudDraw`]) is one.
    #[must_use]
    pub fn draw_count(&self) -> usize {
        self.draws.len()
    }

    /// Number of draw/tile pairs admitted to the raster pass by the prepared
    /// screen bounds. A cloud ([`DotCloudDraw`]) has none: its dots' bounds
    /// are made with their rows, when a route draws the frame.
    ///
    /// This is the deterministic work unit behind the first bounds rejection
    /// in the tile raster loop. It deliberately excludes per-primitive and
    /// adaptive-AA work: callers can compare two camera-bound jobs without
    /// timing noise, while rendering still pays no counter-maintenance cost.
    #[must_use]
    pub fn scheduled_tile_draw_count(&self) -> u64 {
        if let Some(bins) = &self.draw_bins {
            return bins.entries.len() as u64;
        }
        let tile = self.tiling.fine_tile.max(1);
        self.draws.iter().fold(0u64, |count, draw| {
            count.saturating_add(tile_span_count(
                draw.bounds,
                self.camera.pixel_shape(),
                tile,
            ))
        })
    }

    /// Keep identical compiled geometry while comparing the indexed raster
    /// schedule with its full-scan fallback in same-invocation tests.
    #[cfg(test)]
    pub(crate) fn disable_tile_draw_bins_for_test(&mut self) -> bool {
        self.draw_bins.take().is_some()
    }

    #[cfg(test)]
    pub(crate) fn disable_tile_triangle_bins_for_test(&mut self) -> bool {
        self.triangle_bins.take().is_some()
    }

    /// Conservative logical bytes admitted while preparing this job. A
    /// cloud's ([`DotCloudDraw`]) are its dots' draw rows only: the rows of
    /// their triangles are made, and held, while a route draws the frame.
    #[must_use]
    pub const fn preparation_bytes(&self) -> u64 {
        self.preparation_bytes
    }

    /// Fine-tile schedule.
    #[must_use]
    pub const fn tiling(&self) -> Tiling {
        self.tiling
    }

    /// Camera revision that owns every projected/vector/triangle derivation.
    #[must_use]
    pub const fn camera_revision(&self) -> u64 {
        self.camera_revision
    }

    /// Camera captured by this prepared frame.
    ///
    /// Annex executors consume this together with [`Self::prepared_draws`] so
    /// projection, clipping, painter order, and adaptive-AA selection retain one
    /// authority.
    #[cfg(feature = "metal")]
    pub(crate) const fn camera(&self) -> &Camera {
        self.camera
    }

    /// Camera-bound draw IR shared by the CPU and annex executors.
    #[cfg(feature = "metal")]
    pub(crate) fn prepared_draws(&self) -> &[CompiledDraw<'a>] {
        &self.draws
    }

    /// Captured edge-sampling grid (`1`, `2`, or `4`).
    #[cfg(feature = "metal")]
    pub(crate) const fn sample_grid(&self) -> u32 {
        self.sample_grid
    }

    /// Raw-frame layout.
    pub fn layout(&self) -> Result<FrameLayout, FrameError> {
        FrameLayout::tight(
            PixelFormat::Rgba16F,
            self.camera.pixel_width(),
            self.camera.pixel_height(),
        )
    }

    /// Render into a new frame.
    pub fn render(&self, threads: usize) -> Result<FrameBuffer, FrameError> {
        let mut frame = FrameBuffer::new(self.layout()?);
        self.render_into(threads, &mut frame)?;
        Ok(frame)
    }

    /// Render into a caller-owned Rgba16F frame.
    ///
    /// # Errors
    /// Returns [`FrameError::FormatMismatch`] or [`FrameError::DimensionMismatch`]
    /// for a mismatched destination, and [`FrameError::TooLarge`] if covered
    /// scratch geometry is not addressable or cannot be reserved, or if the
    /// rows of the true dots of the job's clouds ([`DotCloudDraw`]), compiled
    /// now, pass its preparation limits or cannot be allocated. Returns
    /// [`FrameError::WorkerSpawnFailed`] if the host cannot start the complete
    /// requested CPU render team. With a bloom, as [`Bloom::apply`] after the
    /// raster.
    pub fn render_into(
        &self,
        threads: usize,
        destination: &mut FrameBuffer,
    ) -> Result<(), FrameError> {
        self.render_into_with_spawner(threads, destination, &NativeScopedSpawner)?;
        match &self.bloom {
            Some(bloom) => bloom.apply(destination, threads),
            None => Ok(()),
        }
    }

    fn render_into_with_spawner<S: ScopedSpawner>(
        &self,
        threads: usize,
        destination: &mut FrameBuffer,
        spawner: &S,
    ) -> Result<(), FrameError> {
        if !self.clouds.is_empty() {
            // The CPU route draws a cloud as its true dots, compiled now.
            return self
                .with_true_dots()
                .map_err(|_| FrameError::TooLarge)?
                .render_into_with_spawner(threads, destination, spawner);
        }
        // W5 wasm tier 1: collapses to 1 on wasm32 (no spawnable threads);
        // the identity on native. See crate::effective_threads.
        let threads = crate::effective_threads(threads);
        if destination.layout().format() != PixelFormat::Rgba16F {
            return Err(FrameError::FormatMismatch {
                expected: "Rgba16F raw frame",
                got: destination.layout().format(),
            });
        }
        if destination.layout().width() != self.camera.pixel_width()
            || destination.layout().height() != self.camera.pixel_height()
        {
            return Err(FrameError::DimensionMismatch);
        }

        let scheduling_tile = self.tiling.fine_tile.max(1);
        let scratch_width = usize::try_from(scheduling_tile.min(self.camera.pixel_width().max(1)))
            .map_err(|_| FrameError::TooLarge)?;
        let scratch_height =
            usize::try_from(scheduling_tile.min(self.camera.pixel_height().max(1)))
                .map_err(|_| FrameError::TooLarge)?;
        let scratch_pixels = scratch_width
            .checked_mul(scratch_height)
            .ok_or(FrameError::TooLarge)?;
        let stride = destination.layout().stride(0);
        let band_bytes = stride
            .checked_mul(scratch_height)
            .ok_or(FrameError::TooLarge)?;
        let workers = threads.max(1);
        self.scratch_pool.begin_frame();
        self.scratch_pool
            .prepare(scratch_pixels, self.sample_grid, workers)?;
        let plane = destination.plane_mut(0);

        if workers == 1 {
            let mut scratch = self.scratch_pool.checkout();
            for (band, bytes) in plane.chunks_mut(band_bytes).enumerate() {
                self.render_band(&mut scratch, band, bytes, stride);
            }
            return Ok(());
        }

        // `chunks_mut` proves the queued bands are write-disjoint. The
        // iterator itself is the queue, so no frame-local vector of borrowed
        // slices is materialized.
        let queue = Mutex::new(plane.chunks_mut(band_bytes).enumerate());
        run_scoped_workers(workers, spawner, || {
            let mut scratch = self.scratch_pool.checkout();
            loop {
                let next = queue.lock().unwrap_or_else(PoisonError::into_inner).next();
                let Some((band, bytes)) = next else { break };
                self.render_band(&mut scratch, band, bytes, stride);
            }
        })?;
        Ok(())
    }

    fn render_band(
        &self,
        scratch: &mut CameraScratch,
        band: usize,
        bytes: &mut [u8],
        stride: usize,
    ) {
        RasterPass {
            camera: self.camera,
            draws: &self.draws,
            draw_bins: self.draw_bins.as_deref(),
            triangle_bins: self.triangle_bins.as_deref(),
            tiling: self.tiling,
            sample_grid: self.sample_grid,
        }
        .render_band(scratch, band, bytes, stride, None, |_, material| material);
    }
}

/// The same painter-ordered raster kernel serves borrowed scoped jobs and
/// immutable captures on persistent workers. Only texture lookup differs.
struct RasterPass<'a, M> {
    camera: &'a Camera,
    draws: &'a [ProjectedDraw<M>],
    draw_bins: Option<&'a TileBoundsBins>,
    triangle_bins: Option<&'a TriangleTileBins>,
    tiling: Tiling,
    sample_grid: u32,
}

impl<M: Copy> RasterPass<'_, M> {
    fn triangle_candidates(&self, draw: usize, triangles: usize, tile: [u32; 2]) -> Option<&[u32]> {
        // True dots and images retain the direct slice loop: no side-table
        // search or index-iterator overhead for their two raster triangles.
        if triangles < TRIANGLE_BIN_MIN_TRIANGLES {
            return None;
        }
        self.triangle_bins?
            .for_draw(draw)
            .map(|bins| bins.indices(tile[0], tile[1]))
    }

    fn render_band<'texture>(
        &self,
        scratch: &mut CameraScratch,
        band: usize,
        bytes: &mut [u8],
        stride: usize,
        cache: Option<&crate::PixelTileCache>,
        material: impl Fn(usize, M) -> TextureMaterial<'texture> + Copy,
    ) {
        // Dispatch once per band. Every pixel, depth test and AA sample below
        // uses a monomorphized kernel, with no engine branch in the hot loop.
        match scratch {
            CameraScratch::Certified(scratch) => {
                self.render_band_with(scratch, band, bytes, stride, cache, material)
            }
            CameraScratch::CertifiedTier(scratch) => {
                self.render_band_with(scratch, band, bytes, stride, cache, material)
            }
            CameraScratch::Fast(scratch) => {
                self.render_band_with(scratch, band, bytes, stride, cache, material)
            }
            CameraScratch::FastTier(scratch) => {
                self.render_band_with(scratch, band, bytes, stride, cache, material)
            }
        }
    }

    fn render_band_with<'texture, K: PixelKernel>(
        &self,
        scratch: &mut TileScratch<K>,
        band: usize,
        bytes: &mut [u8],
        stride: usize,
        cache: Option<&crate::PixelTileCache>,
        material: impl Fn(usize, M) -> TextureMaterial<'texture> + Copy,
    ) {
        let tile = self.tiling.fine_tile.max(1);
        let width = self.camera.pixel_width();
        let height = self.camera.pixel_height();
        let y0 = band as u32 * tile;
        let y1 = (y0 + tile).min(height);
        let columns = width.div_ceil(tile);
        for column in 0..columns {
            let index = band * columns as usize + column as usize;
            if cache.is_some_and(|cache| cache.restore_camera_tile(index, bytes, stride)) {
                continue;
            }
            let x0 = column * tile;
            let x1 = (x0 + tile).min(width);
            self.render_tile(scratch, [x0, y0, x1, y1], bytes, stride, material);
        }
    }

    fn render_tile<'texture, K: PixelKernel>(
        &self,
        scratch: &mut TileScratch<K>,
        rectangle: [u32; 4],
        bytes: &mut [u8],
        stride: usize,
        material: impl Fn(usize, M) -> TextureMaterial<'texture> + Copy,
    ) {
        let [x0, y0, x1, y1] = rectangle;
        let width = (x1 - x0) as usize;
        let height = (y1 - y0) as usize;
        if width == 0 || height == 0 {
            return;
        }
        scratch.clear(width, height, self.camera.background());
        let tile = self.tiling.fine_tile.max(1);
        let tile_position = [x0 / tile, y0 / tile];
        let indices = match self.draw_bins {
            Some(bins) => {
                TileDrawIndices::Binned(bins.indices(tile_position[0], tile_position[1]).iter())
            }
            None => TileDrawIndices::All(0..self.draws.len()),
        };
        if self.sample_grid > 1 {
            for index in indices.clone() {
                let draw = &self.draws[index];
                if !bounds_intersect(draw.bounds, rectangle) {
                    continue;
                }
                match &draw.primitive {
                    ProjectedPrimitive::Triangles { triangles, .. } => {
                        visit_triangle_candidates(
                            triangles,
                            self.triangle_candidates(index, triangles.len(), tile_position),
                            rectangle,
                            |triangle| {
                                scratch.mark_triangle_boundary(triangle, rectangle, width, height)
                            },
                        );
                    }
                    ProjectedPrimitive::Vector(vector) => {
                        scratch.mark_vector_boundaries(
                            self.camera,
                            vector.get(),
                            rectangle,
                            width,
                            height,
                        );
                    }
                    // No bounds, so never here: the CPU route rasters a
                    // cloud's true dots (ThreeDJob::with_true_dots).
                    ProjectedPrimitive::DotCloud { .. } => {}
                }
            }
        }

        for index in indices {
            let draw = &self.draws[index];
            if !bounds_intersect(draw.bounds, rectangle) {
                continue;
            }
            match &draw.primitive {
                ProjectedPrimitive::Triangles { triangles, shader } => {
                    let shader = shader.map_material(|value| material(index, value));
                    visit_triangle_candidates(
                        triangles,
                        self.triangle_candidates(index, triangles.len(), tile_position),
                        rectangle,
                        |triangle| {
                            scratch.raster_triangle(
                                triangle,
                                shader,
                                draw.depth_test,
                                rectangle,
                                width,
                                height,
                            );
                        },
                    );
                }
                ProjectedPrimitive::Vector(vector) => {
                    scratch.raster_vector(
                        self.camera,
                        vector.get(),
                        draw.depth_test,
                        rectangle,
                        width,
                        height,
                    );
                }
                // As in the boundary pass: never here.
                ProjectedPrimitive::DotCloud { .. } => {}
            }
        }

        for local_y in 0..height {
            let row = &mut bytes[local_y * stride..];
            for local_x in 0..width {
                let pixel = scratch.resolve(local_x, local_y, width);
                let offset = (x0 as usize + local_x) * 8;
                write_pixel(K::to_premul(pixel), &mut row[offset..offset + 8]);
            }
        }
    }
}

/// The unindexed branch keeps the original direct slice iteration. Indexed
/// candidates still use the conservative rectangle rejection and the same
/// triangle kernels, whose floor/ceil bounds determine all AA and sample work.
#[inline]
fn visit_triangle_candidates(
    triangles: &[RasterTriangle],
    candidates: Option<&[u32]>,
    rectangle: [u32; 4],
    mut visit: impl FnMut(&RasterTriangle),
) {
    match candidates {
        Some(candidates) => {
            for &index in candidates {
                let triangle = &triangles[index as usize];
                if bounds_intersect(Some(triangle.bounds), rectangle) {
                    visit(triangle);
                }
            }
        }
        None => {
            for triangle in triangles {
                visit(triangle);
            }
        }
    }
}

fn compile_vector<'a>(
    camera: &'a Camera,
    draw: VectorDraw<'a>,
    budget: &mut PreparationBudget,
) -> Result<CompiledDraw<'a>, ThreeDError> {
    let instance = draw
        .plan
        .shapes()
        .instances()
        .get(draw.instance as usize)
        .ok_or(ThreeDError::InvalidVectorInstance)?;
    let shape = draw
        .plan
        .shapes()
        .shape(instance.shape)
        .ok_or(ThreeDError::InvalidVectorInstance)?;
    let mut style = draw
        .plan
        .styles()
        .get(instance.style)
        .cloned()
        .ok_or(ThreeDError::InvalidVectorInstance)?;
    if !style.is_fixed_in_frame.is_finite()
        || !finite3(style.shading)
        || style
            .clip_planes
            .iter()
            .flatten()
            .any(|value| !value.is_finite())
    {
        return Err(ThreeDError::NonFinite);
    }

    let all = draw.plan.segments();
    let lo = (shape.first_segment as usize).min(all.len());
    let hi = (lo + shape.segment_count as usize).min(all.len());
    let source = &all[lo..hi];
    // Apply the linear map before deriving the path normal, but keep translation
    // out of that calculation so two translated instances cannot acquire
    // different floating-point normals through cancellation of large
    // coordinates.
    let mut world_segments = Vec::new();
    reserve_temporary(
        budget,
        &mut world_segments,
        "transformed vector segments",
        source.len(),
    )?;
    for segment in source {
        world_segments.push(Segment {
            p0: instance.placement.apply_vector(segment.p0),
            p1: instance.placement.apply_vector(segment.p1),
            p2: instance.placement.apply_vector(segment.p2),
            s0: segment.s0,
            s1: segment.s1,
        });
    }
    // Preserve retained spans only for structurally proven similarities. A
    // general affine map changes relative curve lengths and must take the
    // scalar arc-length oracle before gradients and stroke ramps consume them.
    if !retains_normalized_arc_length(instance.placement) {
        reparameterize_arc_length(&mut world_segments);
    }
    let normal = shape_unit_normal(&world_segments, &shape.subpath_starts);
    let translation = instance.placement.translation();
    for segment in &mut world_segments {
        segment.p0 = add(segment.p0, translation);
        segment.p1 = add(segment.p1, translation);
        segment.p2 = add(segment.p2, translation);
    }

    // The canonical XY view has the same affine stroke construction as
    // FrameJob, even when a mixed scene makes this vector use the camera
    // route. Point-facing billboard offsets tilt out of that plane and
    // spuriously widen off-axis strokes after perspective division. Prove
    // the entire transformed vector and its camera/style here, then reuse
    // the existing flat construction in this private prepared style only.
    // True perspective, lighting, depth and clipping keep their authored
    // construction, and the retained Style/Stage uniform is never rewritten.
    if !style.flat_stroke
        && !style.depth_test
        && style.shading == [0.0; 3]
        && style.clip_planes == [[0.0; 4]; 4]
        && style.is_fixed_in_frame == 0.0
        && !style.scale_stroke_with_zoom
        && world_segments
            .iter()
            .flat_map(|segment| [segment.p0, segment.p1, segment.p2])
            .all(|point| point[2] == 0.0)
        && crate::PlanarCapturePolicy::for_output(
            camera.pixel_shape(),
            fmn_core::constants::FRAME_HEIGHT,
        )
        .is_ok_and(|policy| policy.camera_refusal(camera).is_none())
    {
        style.flat_stroke = true;
    }

    let draws_fill = style.draws_fill();
    let draws_stroke = style.draws_stroke();
    let mut fill_pieces = Vec::new();
    let mut curves = Vec::new();
    let mut curve_starts = Vec::new();
    let starts = &shape.subpath_starts;
    let world_segment_count =
        u32::try_from(world_segments.len()).map_err(|_| ThreeDError::PreparationLimitExceeded {
            resource: "vector segment indices",
            limit: u64::from(u32::MAX),
            requested: u64::try_from(world_segments.len()).unwrap_or(u64::MAX),
        })?;
    for (subpath, &start) in starts.iter().enumerate() {
        let end = starts
            .get(subpath + 1)
            .copied()
            .unwrap_or(world_segment_count)
            .min(world_segment_count);
        let subpath = &world_segments[start as usize..end as usize];
        if draws_fill {
            let mut controls = Vec::new();
            reserve_temporary(
                budget,
                &mut controls,
                "fill-contour controls",
                subpath.len(),
            )?;
            for segment in subpath {
                controls.push([segment.p0, segment.p1, segment.p2]);
            }
            let byte_clip_limit = budget.remaining_buffer_rows::<ClippedFillQuadratic>() / 2;
            let clipped_contour = camera
                .project_fill_contour(
                    &controls,
                    style.is_fixed_in_frame,
                    style.clip_planes,
                    byte_clip_limit,
                )
                .map_err(|error| {
                    camera_preparation_error(
                        error,
                        budget,
                        u64::try_from(std::mem::size_of::<ClippedFillQuadratic>())
                            .unwrap_or(u64::MAX),
                    )
                })?;
            let clip_rows = clipped_contour.len().checked_mul(2).ok_or(
                ThreeDError::PreparationSizeOverflow {
                    resource: "fill-contour clipping",
                },
            )?;
            budget.charge_buffer::<ClippedFillQuadratic>("fill-contour clipping", clip_rows)?;
            for clipped in clipped_contour {
                let rational = RationalPiece {
                    p: clipped.screen_controls(camera.pixel_shape()),
                };
                let piece_limit = budget.remaining_rows::<MonoPiece>(PreparationRows::FillPieces);
                let report = fill::append_rational_with_limit(
                    &rational,
                    PERSPECTIVE_VECTOR_TOLERANCE_PX,
                    &mut fill_pieces,
                    piece_limit,
                )
                .map_err(|error| match error {
                    fill::RationalError::CrossesHorizon => ThreeDError::UnclippedHorizon,
                    fill::RationalError::PieceLimitExceeded { requested, .. } => {
                        ThreeDError::PreparationLimitExceeded {
                            resource: PreparationRows::FillPieces.resource(),
                            limit: budget.limits.max_fill_pieces,
                            requested: budget
                                .fill_pieces
                                .saturating_add(u64::try_from(requested).unwrap_or(u64::MAX)),
                        }
                    }
                    fill::RationalError::AllocationFailed {
                        resource,
                        requested,
                    } => ThreeDError::PreparationAllocationFailed {
                        resource,
                        requested: u64::try_from(requested).unwrap_or(u64::MAX),
                    },
                })?;
                budget.charge_rows::<MonoPiece>(PreparationRows::FillPieces, report.pieces)?;
                if report.capped {
                    return Err(ThreeDError::PerspectiveToleranceExceeded);
                }
            }
        }

        let mut run_last_world: Option<Vec3> = None;
        for segment in subpath {
            let byte_clip_limit = budget.remaining_buffer_rows::<ClippedQuadratic>() / 2;
            let world = [segment.p0, segment.p1, segment.p2];
            let margin_pixels = if draws_stroke {
                let join_extent = if style.joint_type == fmn_mobject::JointType::Miter {
                    crate::stroke::MITER_LIMIT
                } else {
                    1.0
                };
                // Reuse the screen-space width bound used by vector bounds
                // and curve bins. World-space plane padding is insufficient
                // for radial caps under partial fixed-frame transforms.
                perspective_stroke_reach_px(camera, &style, world)
                    .map(|reach| {
                        reach * join_extent
                            + 0.5 * aa_ramp_width(&style)
                            + PERSPECTIVE_VECTOR_TOLERANCE_PX
                    })
                    .filter(|margin| margin.is_finite())
            } else {
                Some(0.0)
            };
            let projected = camera
                .project_stroke_quadratic_with_limit(
                    world,
                    style.is_fixed_in_frame,
                    // Both user and camera-side planes clip the stroke
                    // surface, not its centerline. An unbounded reach keeps
                    // the centerline; depth and fragment clipping still apply.
                    margin_pixels,
                    byte_clip_limit,
                )
                .map_err(|error| {
                    camera_preparation_error(
                        error,
                        budget,
                        u64::try_from(std::mem::size_of::<ClippedQuadratic>()).unwrap_or(u64::MAX),
                    )
                })?;
            let clip_rows =
                projected
                    .len()
                    .checked_mul(2)
                    .ok_or(ThreeDError::PreparationSizeOverflow {
                        resource: "projected quadratic clipping",
                    })?;
            budget.charge_buffer::<ClippedQuadratic>("projected quadratic clipping", clip_rows)?;
            for clipped in projected {
                let rational = RationalPiece {
                    p: clipped.screen_controls(camera.pixel_shape()),
                };
                let starts_run =
                    run_last_world.is_none_or(|point| !points_close(point, clipped.world[0]));
                if starts_run {
                    let start = u32::try_from(curves.len()).map_err(|_| {
                        ThreeDError::PreparationLimitExceeded {
                            resource: "projected curve indices",
                            limit: u64::from(u32::MAX),
                            requested: u64::try_from(curves.len())
                                .unwrap_or(u64::MAX)
                                .saturating_add(1),
                        }
                    })?;
                    reserve_temporary(budget, &mut curve_starts, "projected curve starts", 1)?;
                    curve_starts.push(start);
                }
                let s0 = segment_s_at(segment, clipped.source_t[0]);
                let s1 = segment_s_at(segment, clipped.source_t[1]);
                append_projected_curves(rational, clipped.world, s0, s1, 0, &mut curves, budget)?;
                run_last_world = Some(clipped.world[2]);
            }
        }
    }

    let mut joins = if matches!(
        style.joint_type,
        fmn_mobject::JointType::Auto | fmn_mobject::JointType::NoJoint
    ) {
        Vec::new()
    } else {
        let mut screen_segments = Vec::new();
        reserve_temporary(
            budget,
            &mut screen_segments,
            "projected screen segments",
            curves.len(),
        )?;
        for piece in &curves {
            screen_segments.push(piece.screen);
        }
        build_join_wedges(&screen_segments, &curve_starts, &style, budget)?
    };
    for join in &mut joins {
        if let Some(curve) = curves.iter().min_by(|a, b| {
            let distance = |piece: &ProjectedCurvePiece| {
                let dx = piece.screen.p2[0] - join.anchor[0];
                let dy = piece.screen.p2[1] - join.anchor[1];
                dx * dx + dy * dy
            };
            distance(a).total_cmp(&distance(b))
        }) {
            join.half_width = projected_width_toward(
                camera,
                &style,
                normal,
                CurvePosition {
                    world: curve.world,
                    t: 1.0,
                    s: curve.screen.s1,
                },
                [
                    join.anchor[0] + join.bisector[0],
                    join.anchor[1] + join.bisector[1],
                ],
                None,
            );
        }
    }
    let planar = vector_is_planar(&world_segments, normal);
    let fill_plane = if planar {
        world_segments
            .first()
            .map(|segment| [normal[0], normal[1], normal[2], -dot(normal, segment.p0)])
    } else {
        None
    };
    if style.depth_test && draws_fill && !planar {
        return Err(ThreeDError::NonPlanarVectorDepth);
    }
    if draws_fill && !fill::fill_is_flat(&style) && !planar {
        return Err(ThreeDError::NonPlanarVectorGradient);
    }
    if draws_fill && style.shading != [0.0; 3] && !planar {
        return Err(ThreeDError::NonPlanarVectorShading);
    }
    let field = if draws_fill && !fill::fill_is_flat(&style) {
        match fill_plane {
            Some(plane) => PlanarGradientField::build(
                &world_segments,
                &shape.subpath_starts,
                plane,
                budget,
                style.fill_profile.as_deref(),
            )?,
            None => None,
        }
    } else {
        None
    };
    let bounds = vector_bounds(camera, &style, &fill_pieces, &curves);
    let bins = build_curve_bins(camera, &style, &curves, budget)?;
    let vector = CompiledVector {
        fill: fill_pieces,
        curves,
        joins,
        field,
        style: style.clone(),
        normal,
        fill_plane,
        draws_fill,
        draws_stroke,
        bins,
    };
    let mut vector_rows = Vec::new();
    budget.reserve_retained(&mut vector_rows, "compiled vector rows", 1)?;
    vector_rows.push(vector);
    Ok(CompiledDraw {
        primitive: CompiledPrimitive::Vector(CompiledVectorSlot(vector_rows.into())),
        depth_test: style.depth_test,
        bounds,
    })
}

fn unit_screen_map() -> ScreenMap {
    ScreenMap {
        scale: 1.0,
        origin: [0.0; 2],
        y_up: false,
    }
}

#[derive(Debug, Default)]
struct CountingSink {
    rows: usize,
}

impl<T> Sink<T> for CountingSink {
    fn len(&self) -> usize {
        self.rows
    }

    fn try_reserve(&mut self, _additional: usize) -> Result<(), TryReserveError> {
        Ok(())
    }

    fn put(&mut self, _value: T) {
        self.rows += 1;
    }
}

fn build_join_wedges(
    segments: &[Segment],
    subpath_starts: &[u32],
    style: &Style,
    budget: &mut PreparationBudget,
) -> Result<Vec<crate::stroke::JoinWedge>, ThreeDError> {
    if matches!(
        style.joint_type,
        fmn_mobject::JointType::Auto | fmn_mobject::JointType::NoJoint
    ) {
        return Ok(Vec::new());
    }

    let mut pairs: Pool<(usize, usize)> = Pool::default();
    budget.charge_buffer::<(usize, usize)>("join corner pairs", segments.len())?;
    pairs
        .try_reserve(segments.len())
        .map_err(|_| ThreeDError::PreparationAllocationFailed {
            resource: "join corner pairs",
            requested: u64::try_from(segments.len()).unwrap_or(u64::MAX),
        })?;
    let mut count = CountingSink::default();
    crate::stroke::join_wedges_into(
        &mut count,
        &mut pairs,
        segments,
        subpath_starts,
        style,
        unit_screen_map(),
        [0.0; 2],
    );

    let mut joins = Vec::new();
    budget.reserve_retained(&mut joins, "join wedges", count.rows)?;
    pairs.clear();
    crate::stroke::join_wedges_into(
        &mut joins,
        &mut pairs,
        segments,
        subpath_starts,
        style,
        unit_screen_map(),
        [0.0; 2],
    );
    debug_assert_eq!(joins.len(), count.rows);
    Ok(joins)
}

fn points_close(a: Vec3, b: Vec3) -> bool {
    let scale = a
        .iter()
        .chain(&b)
        .fold(1.0f64, |largest, value| largest.max(value.abs()));
    sub(a, b)
        .iter()
        .all(|value| value.abs() <= 128.0 * f64::EPSILON * scale)
}

fn segment_s_at(segment: &Segment, t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    if t == 0.0 {
        return segment.s0;
    }
    if t == 1.0 && (segment.p0 != segment.p1 || segment.p1 != segment.p2) {
        return segment.s0 + (segment.s1 - segment.s0);
    }
    let total = fmn_geom::arclength::quadratic_arc_length(segment.p0, segment.p1, segment.p2);
    if total <= 0.0 {
        return segment.s0;
    }
    let partial =
        fmn_geom::bezier::partial_quadratic(&[segment.p0, segment.p1, segment.p2], 0.0, t);
    let fraction =
        fmn_geom::arclength::quadratic_arc_length(partial[0], partial[1], partial[2]) / total;
    segment.s0 + (segment.s1 - segment.s0) * fraction.clamp(0.0, 1.0)
}

fn append_projected_curves(
    rational: RationalPiece,
    world: [Vec3; 3],
    s0: f64,
    s1: f64,
    depth: u32,
    output: &mut Vec<ProjectedCurvePiece>,
    budget: &mut PreparationBudget,
) -> Result<(), ThreeDError> {
    let error = rational.deviation_px();
    if error <= PERSPECTIVE_VECTOR_TOLERANCE_PX {
        let curve = rational.integral_approximation();
        budget.reserve_rows(output, PreparationRows::ProjectedCurves, 1)?;
        output.push(ProjectedCurvePiece {
            screen: Segment {
                p0: [curve.p0[0], curve.p0[1], 0.0],
                p1: [curve.p1[0], curve.p1[1], 0.0],
                p2: [curve.p2[0], curve.p2[1], 0.0],
                s0,
                s1,
            },
            world,
        });
        return Ok(());
    }
    if depth >= fill::FLATTEN_MAX_DEPTH {
        return Err(ThreeDError::PerspectiveToleranceExceeded);
    }
    let (rational_left, rational_right) = rational.split(0.5);
    let (world_left, world_right) = split_world_quadratic(world, 0.5);
    let left_length =
        fmn_geom::arclength::quadratic_arc_length(world_left[0], world_left[1], world_left[2]);
    let right_length =
        fmn_geom::arclength::quadratic_arc_length(world_right[0], world_right[1], world_right[2]);
    let fraction = if left_length + right_length > 0.0 {
        left_length / (left_length + right_length)
    } else {
        0.5
    };
    let middle = s0 + (s1 - s0) * fraction;
    append_projected_curves(
        rational_left,
        world_left,
        s0,
        middle,
        depth + 1,
        output,
        budget,
    )?;
    append_projected_curves(
        rational_right,
        world_right,
        middle,
        s1,
        depth + 1,
        output,
        budget,
    )
}

fn split_world_quadratic(world: [Vec3; 3], t: f64) -> ([Vec3; 3], [Vec3; 3]) {
    let lerp = |a: Vec3, b: Vec3| add(a, mul(sub(b, a), t));
    let q0 = lerp(world[0], world[1]);
    let q1 = lerp(world[1], world[2]);
    let r = lerp(q0, q1);
    ([world[0], q0, r], [r, q1, world[2]])
}

fn shape_unit_normal(segments: &[Segment], subpath_starts: &[u32]) -> Vec3 {
    let mut area = [0.0; 3];
    let add_edge = |area: &mut Vec3, p0: Vec3, p1: Vec3| {
        area[0] += 0.5 * (p0[1] + p1[1]) * (p1[2] - p0[2]);
        area[1] += 0.5 * (p0[2] + p1[2]) * (p1[0] - p0[0]);
        area[2] += 0.5 * (p0[0] + p1[0]) * (p1[1] - p0[1]);
    };
    for (subpath, &start) in subpath_starts.iter().enumerate() {
        let end = subpath_starts
            .get(subpath + 1)
            .copied()
            .map_or(segments.len(), |end| {
                usize::try_from(end).unwrap_or(usize::MAX)
            });
        let lo = usize::try_from(start)
            .unwrap_or(usize::MAX)
            .min(segments.len());
        let hi = end.min(segments.len());
        if lo >= hi {
            continue;
        }
        let first = segments[lo].p0;
        let mut previous = first;
        for segment in &segments[lo + 1..hi] {
            add_edge(&mut area, previous, segment.p0);
            previous = segment.p0;
        }
        let end = segments[hi - 1].p2;
        add_edge(&mut area, previous, end);
        add_edge(&mut area, end, first);
    }
    normalize(area).unwrap_or_else(|| {
        segments.first().map_or([0.0, 0.0, 1.0], |segment| {
            unit_normal(segment.p0, segment.p1, segment.p2)
        })
    })
}

fn vector_is_planar(segments: &[Segment], normal: Vec3) -> bool {
    // Marionette's authoritative RecordBuffer stores point lanes as `f32`.
    // Lumen widens them to `f64`, but that cannot recover the rounding already
    // present in irrational coordinates (the Dodecahedron's golden-ratio
    // faces are the canonical example).  Bound the accumulated subtraction,
    // normal, and dot-product error by a small multiple of the source-lane
    // epsilon.  The scale is strictly local so translating a shape cannot
    // weaken the fail-closed test.
    const F32_PLANAR_ERROR_FACTOR: f64 = 8.0;

    let Some(origin) = segments.first().map(|segment| segment.p0) else {
        return true;
    };
    let scale = segments
        .iter()
        .flat_map(|segment| [segment.p0, segment.p1, segment.p2])
        .flat_map(|point| sub(point, origin))
        .fold(0.0f64, |largest, value| largest.max(value.abs()));
    let tolerance = F32_PLANAR_ERROR_FACTOR * f64::from(f32::EPSILON) * scale;
    segments
        .iter()
        .flat_map(|segment| [segment.p0, segment.p1, segment.p2])
        .all(|point| dot(normal, sub(point, origin)).abs() <= tolerance)
}

impl PlanarGradientField {
    fn build(
        segments: &[Segment],
        subpath_starts: &[u32],
        plane: [f64; 4],
        budget: &mut PreparationBudget,
        profile: Option<&crate::FillProfile>,
    ) -> Result<Option<Self>, ThreeDError> {
        let normal = [plane[0], plane[1], plane[2]];
        let absolute = [normal[0].abs(), normal[1].abs(), normal[2].abs()];
        let reference = if absolute[0] <= absolute[1] && absolute[0] <= absolute[2] {
            [1.0, 0.0, 0.0]
        } else if absolute[1] <= absolute[2] {
            [0.0, 1.0, 0.0]
        } else {
            [0.0, 0.0, 1.0]
        };
        let Some(u) = normalize(cross(reference, normal)) else {
            return Ok(None);
        };
        let Some(v) = normalize(cross(normal, u)) else {
            return Ok(None);
        };
        let origin = mul(normal, -plane[3]);
        let coordinates = |point: Vec3| {
            let relative = sub(point, origin);
            [dot(relative, u), dot(relative, v), 0.0]
        };
        let mut planar_segments = Vec::new();
        reserve_temporary(
            budget,
            &mut planar_segments,
            "planar gradient segments",
            segments.len(),
        )?;
        for segment in segments {
            planar_segments.push(Segment {
                p0: coordinates(segment.p0),
                p1: coordinates(segment.p1),
                p2: coordinates(segment.p2),
                s0: segment.s0,
                s1: segment.s1,
            });
        }
        let mut points = Vec::new();
        let mut params = Vec::new();
        let mut next = Vec::new();
        let mut edge_params = Vec::new();
        let stations = if planar_segments.is_empty() {
            0
        } else {
            profile.map_or_else(
                || GradientField::station_capacity(subpath_starts.len()),
                |p| GradientField::profile_station_capacity(subpath_starts.len(), p.knots().len()),
            )
        };
        budget.reserve_retained(&mut points, "gradient station points", stations)?;
        budget.reserve_retained(&mut params, "gradient station parameters", stations)?;
        if subpath_starts.len() > 1 || profile.is_some() {
            budget.reserve_retained(&mut next, "gradient station edges", stations)?;
            budget.reserve_retained(&mut edge_params, "gradient edge parameters", stations)?;
        }
        if let Some(profile) = profile {
            GradientField::build_profile_into(
                &mut points,
                &mut params,
                &mut next,
                &mut edge_params,
                &planar_segments,
                subpath_starts,
                unit_screen_map(),
                profile,
            );
        } else {
            GradientField::build_contours_into(
                &mut points,
                &mut params,
                &mut next,
                &mut edge_params,
                &planar_segments,
                subpath_starts,
                unit_screen_map(),
            );
        }
        Ok(Some(Self {
            points,
            params,
            next,
            edge_params,
            origin,
            u,
            v,
        }))
    }

    fn param_at(&self, world: Vec3) -> f64 {
        let relative = sub(world, self.origin);
        let point = [dot(relative, self.u), dot(relative, self.v)];
        if self.next.is_empty() {
            GradientField::from_parts(&self.points, &self.params).param_at(point, [0.0; 2])
        } else {
            GradientField::from_contours(&self.points, &self.params, &self.next, &self.edge_params)
                .param_at(point, [0.0; 2])
        }
    }

    fn rgba_at(&self, profile: &crate::FillProfile, world: Vec3) -> [f32; 4] {
        let relative = sub(world, self.origin);
        let point = [dot(relative, self.u), dot(relative, self.v)];
        if self.next.is_empty() {
            GradientField::from_parts(&self.points, &self.params).rgba_at(profile, point, [0.; 2])
        } else {
            GradientField::from_contours(&self.points, &self.params, &self.next, &self.edge_params)
                .rgba_at(profile, point, [0.; 2])
        }
    }
}

fn vector_bounds(
    camera: &Camera,
    style: &Style,
    fill: &[MonoPiece],
    curves: &[ProjectedCurvePiece],
) -> Option<[f64; 4]> {
    let mut bounds = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for piece in fill {
        for point in [piece.p0, piece.p1, piece.p2] {
            bounds[0] = bounds[0].min(point[0]);
            bounds[1] = bounds[1].min(point[1]);
            bounds[2] = bounds[2].max(point[0]);
            bounds[3] = bounds[3].max(point[1]);
        }
    }
    let mut stroke_pad = 0.0f64;
    for curve in curves {
        for point in [curve.screen.p0, curve.screen.p1, curve.screen.p2] {
            bounds[0] = bounds[0].min(point[0]);
            bounds[1] = bounds[1].min(point[1]);
            bounds[2] = bounds[2].max(point[0]);
            bounds[3] = bounds[3].max(point[1]);
        }
    }
    let visible_stroke = style.draws_stroke();
    if visible_stroke {
        let mut bounded = true;
        for curve in curves {
            let Some(reach) = perspective_stroke_reach_px(camera, style, curve.world) else {
                bounded = false;
                break;
            };
            stroke_pad = stroke_pad.max(reach);
        }
        if bounded && style.joint_type == fmn_mobject::JointType::Miter {
            stroke_pad *= crate::stroke::MITER_LIMIT;
        } else if !bounded {
            // A stroke whose offset slab can meet the projection horizon may
            // legally reach any viewport tile. Keep the old fail-closed bound
            // for precisely that case; ordinary perspective strokes no longer
            // inherit its full-frame fanout.
            bounds[0] = bounds[0].min(0.0);
            bounds[1] = bounds[1].min(0.0);
            bounds[2] = bounds[2].max(f64::from(camera.pixel_width()));
            bounds[3] = bounds[3].max(f64::from(camera.pixel_height()));
        }
    }
    if !bounds[0].is_finite() {
        return None;
    }
    let pad = stroke_pad + f64::from(style.anti_alias_width);
    Some([
        bounds[0] - pad,
        bounds[1] - pad,
        bounds[2] + pad,
        bounds[3] + pad,
    ])
}

/// Conservative screen-space radius of a perspective stroke around one
/// projected centreline piece.
///
/// Camera projection is affine in homogeneous clip space. For an offset `d`
/// with `|d| <= h`, each clip component changes by at most `h` times the norm
/// of that component's affine row. With positive centreline weights,
/// `X(t)/W(t)` and `Y(t)/W(t)` are weighted averages of their control ratios.
/// Therefore
///
/// `|(X+dX)/(W+dW) - X/W| <= (|dX| + max|X/W| |dW|) / (min W - |dW|)`.
///
/// Positive Bernstein weights bound each projected ratio by its control-point
/// ratios, even before lateral clipping. If a control weight is non-positive
/// or the offset can consume the lower `W` bound, there is no finite slab and
/// the caller must retain its conservative fallback.
fn perspective_stroke_reach_px(camera: &Camera, style: &Style, world: [Vec3; 3]) -> Option<f64> {
    const ROUNDING_MARGIN: f64 = 256.0 * f64::EPSILON;

    let widest = f64::from(style.maximum_stroke_width());
    let half_world = stroke_half_world(camera, style, widest);
    if half_world == 0.0 {
        return Some(0.0);
    }

    let clip = world.map(|point| camera.project(point, style.is_fixed_in_frame).clip);
    if clip.iter().flatten().any(|value| !value.is_finite()) {
        return None;
    }
    let w_scale = clip
        .iter()
        .map(|point| point[3].abs())
        .fold(1.0f64, f64::max);
    let min_w = clip
        .iter()
        .map(|point| point[3])
        .fold(f64::INFINITY, f64::min)
        - ROUNDING_MARGIN * w_scale;
    if min_w <= 0.0 {
        return None;
    }

    let frame = camera.frame();
    let view = frame.view_matrix();
    let factors = camera.frame_rescale_factors();
    let fixed = style.is_fixed_in_frame;
    let world_mix = 1.0 - fixed;
    let projection_row = |row: usize| -> Vec3 {
        std::array::from_fn(|column| {
            factors[row] * (world_mix * view[row][column] + if row == column { fixed } else { 0.0 })
        })
    };
    let inflate = |value: f64| value * (1.0 + ROUNDING_MARGIN) + ROUNDING_MARGIN;
    let delta_x = inflate(half_world * length(projection_row(0)));
    let delta_y = inflate(half_world * length(projection_row(1)));
    // clip W = 1 - projected Z, so its directional row is the negated Z row
    // and has the same Euclidean norm.
    let delta_w = inflate(half_world * length(projection_row(2)));
    let denominator = min_w - delta_w;
    if denominator <= 0.0 || !denominator.is_finite() {
        return None;
    }

    let ratio = |axis: usize| -> Option<f64> {
        clip.iter().try_fold(0.0f64, |largest, point| {
            (point[3] > 0.0).then(|| largest.max((point[axis] / point[3]).abs()))
        })
    };
    let ratio_x = ratio(0)?;
    let ratio_y = ratio(1)?;
    let x = inflate(
        0.5 * f64::from(camera.pixel_width()) * (delta_x + ratio_x * delta_w) / denominator,
    );
    let y = inflate(
        0.5 * f64::from(camera.pixel_height()) * (delta_y + ratio_y * delta_w) / denominator,
    );
    let reach = inflate((x * x + y * y).sqrt());
    reach.is_finite().then_some(reach)
}

fn compile_surface<'a>(
    camera: &'a Camera,
    projection: &Projection,
    draw: SurfaceDraw<'a>,
    budget: &mut PreparationBudget,
) -> Result<CompiledDraw<'a>, ThreeDError> {
    compile_surface_on(camera, projection, draw, budget, 1)
}

/// Final screen-space triangles in painter order, using the same placement,
/// clipping and face sorting as the camera renderer. Only geometry is built.
pub(crate) fn surface_triangles_for_svg(
    camera: &Camera,
    draw: SurfaceDraw<'_>,
    max_triangles: usize,
) -> Result<ProjectedRows<RasterTriangle>, ThreeDError> {
    let limits = ThreeDPreparationLimits::default();
    let mut budget = PreparationBudget::new(ThreeDPreparationLimits {
        max_raster_triangles: limits.max_raster_triangles.min(max_triangles as u64),
        ..limits
    });
    let result = compile_surface(camera, &camera.projection(), draw, &mut budget)?;
    let ProjectedPrimitive::Triangles { triangles, .. } = result.primitive else {
        unreachable!("surface compilation produces only triangles")
    };
    Ok(triangles)
}

/// [`compile_surface`], its faces compiled on up to `threads` threads when
/// it has at least [`PARALLEL_SURFACE_FACES`] ([`compile_faces_round`]):
/// every row, every charge and any error are the one-thread compile's.
fn compile_surface_on<'a>(
    camera: &'a Camera,
    projection: &Projection,
    draw: SurfaceDraw<'a>,
    budget: &mut PreparationBudget,
    threads: usize,
) -> Result<CompiledDraw<'a>, ThreeDError> {
    if !draw.is_fixed_in_frame.is_finite()
        || !finite3(draw.shading)
        || draw
            .clip_planes
            .iter()
            .flatten()
            .any(|value| !value.is_finite())
    {
        return Err(ThreeDError::NonFinite);
    }
    let light = camera.light_source_position();
    let camera_position = camera.location();
    let face_order = surface_face_order(draw.mesh, camera_position, budget)?;
    let faces = SurfaceFaces {
        camera,
        projection,
        draw: &draw,
        faces: draw.mesh.indices.as_chunks::<3>().0,
        face_order: &face_order,
        light,
        camera_position,
    };
    let mut triangles = Vec::new();
    compile_faces_round(&faces, &mut triangles, budget, threads)?;
    let shader = match draw.material {
        SurfaceMaterial::VertexColor => Shader::Gouraud,
        SurfaceMaterial::Texture(material) => Shader::Texture {
            material,
            shading: draw.shading,
            light_position: light,
            camera_position,
        },
    };
    Ok(CompiledDraw {
        bounds: union_bounds(&triangles),
        primitive: CompiledPrimitive::Triangles {
            triangles: triangles.into(),
            shader,
        },
        depth_test: draw.depth_test,
    })
}

/// A surface draw's faces as [`compile_surface_on`] compiles them, with
/// what every face needs, found once for the draw.
struct SurfaceFaces<'s, 'a> {
    camera: &'a Camera,
    projection: &'s Projection,
    draw: &'s SurfaceDraw<'a>,
    faces: &'s [[u32; 3]],
    /// The painter order, when the mesh sorts its faces to the camera.
    face_order: &'s [(f64, usize)],
    light: Vec3,
    camera_position: Vec3,
}

impl SurfaceFaces<'_, '_> {
    /// Append the face at `index` in painter order to `output`.
    fn append(
        &self,
        index: usize,
        output: &mut Vec<RasterTriangle>,
        budget: &mut PreparationBudget,
    ) -> Result<(), ThreeDError> {
        let draw = self.draw;
        let triangle = &self.faces[self
            .face_order
            .get(index)
            .map_or(index, |&(_, ordinal)| ordinal)];
        let vertices = [
            draw.mesh.vertices[triangle[0] as usize],
            draw.mesh.vertices[triangle[1] as usize],
            draw.mesh.vertices[triangle[2] as usize],
        ];
        let world = vertices.map(|vertex| {
            // Both surface vertex shaders normalize `d_normal_point - point`
            // before emitting the varying. TexturedSurface then interpolates
            // that varying without normalizing it again in the fragment
            // shader, which is subtle but visible on coarse curved grids.
            let unit_normal = normalize(vertex.normal).unwrap_or([0.0, -1.0, 0.0]);
            let color = match draw.material {
                SurfaceMaterial::VertexColor => finalize_color(
                    vertex.color,
                    vertex.point,
                    unit_normal,
                    draw.shading,
                    self.light,
                    self.camera_position,
                ),
                SurfaceMaterial::Texture(_) => vertex.color,
            };
            WorldVertex {
                attributes: Attributes {
                    world: vertex.point,
                    normal: unit_normal,
                    color: rgba_array(color),
                    uv: vertex.uv,
                    opacity: vertex.opacity,
                },
            }
        });
        append_clipped_triangle(
            self.camera,
            self.projection,
            &world,
            draw.is_fixed_in_frame,
            draw.clip_planes,
            output,
            budget,
        )
    }

    /// Append the faces at `indices` in painter order to `output`.
    fn append_all(
        &self,
        indices: std::ops::Range<usize>,
        output: &mut Vec<RasterTriangle>,
        budget: &mut PreparationBudget,
    ) -> Result<(), ThreeDError> {
        for index in indices {
            self.append(index, output, budget)?;
        }
        Ok(())
    }
}

/// A surface with fewer faces than this compiles them on the calling
/// thread: starting workers would cost more than the faces. A judgment, not
/// a measured crossover.
const PARALLEL_SURFACE_FACES: usize = 4096;

/// The fewest faces a surface worker compiles ahead.
const FACES_PER_WORKER: usize = 1024;

/// Append `surface`'s faces in painter order to `output`, as one thread
/// appends them. With `threads` above one and at least
/// [`PARALLEL_SURFACE_FACES`] faces, the calling thread compiles the first
/// share of them under `budget` while workers compile the others ahead
/// ([`compile_faces_ahead`]); then each of their rows is charged to `budget`
/// in order, as the face that made it charged it. A worker that stopped,
/// at a face that failed or at the end of its share of the rows `budget`
/// still admitted, leaves the rest to the calling thread from that face, so
/// every row, every charge and any error are the one-thread compile's.
fn compile_faces_round(
    surface: &SurfaceFaces<'_, '_>,
    output: &mut Vec<RasterTriangle>,
    budget: &mut PreparationBudget,
    threads: usize,
) -> Result<(), ThreeDError> {
    let count = surface.faces.len();
    let workers = threads.min(count / FACES_PER_WORKER).min(MAX_DOT_WORKERS);
    if count < PARALLEL_SURFACE_FACES || workers < 2 {
        return surface.append_all(0..count, output, budget);
    }
    let allowance = budget.remaining_rows::<RasterTriangle>(PreparationRows::RasterTriangles);
    let per_worker = count.div_ceil(workers);
    let (first, ahead) = std::thread::scope(|scope| {
        let handles: Vec<_> = (per_worker..count)
            .step_by(per_worker)
            .map(|start| {
                let faces = start..count.min(start + per_worker);
                let share = allowance_share(allowance, faces.len(), count);
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || compile_faces_ahead(surface, faces, share))
                    .ok()
            })
            .collect();
        let first = surface.append_all(0..per_worker, output, budget);
        // A worker that could not start compiled nothing ahead.
        let ahead: Vec<(Vec<RasterTriangle>, usize)> = handles
            .into_iter()
            .map(
                |handle| match handle.map(std::thread::ScopedJoinHandle::join) {
                    Some(Ok(done)) => done,
                    Some(Err(panic)) => std::panic::resume_unwind(panic),
                    None => (Vec::new(), 0),
                },
            )
            .collect();
        (first, ahead)
    });
    let rows_ahead = ahead.iter().map(|(rows, _)| rows.len()).sum();
    #[cfg(test)]
    FACE_ROUNDS.with_borrow_mut(|rounds| {
        let done: usize = ahead.iter().map(|&(_, done)| done).sum();
        rounds.push((allowance, rows_ahead, done == count - per_worker));
    });
    first?;
    // Room for every row ahead at once. Each row is still admitted as one
    // thread admits it; without the room, each row grows the rows as one
    // thread grows them.
    let room = output.try_reserve(rows_ahead).is_ok();
    let mut next = per_worker;
    for (rows, done) in ahead {
        for row in rows {
            if room {
                budget.charge_rows::<RasterTriangle>(PreparationRows::RasterTriangles, 1)?;
            } else {
                budget.reserve_rows(output, PreparationRows::RasterTriangles, 1)?;
            }
            output.push(row);
        }
        let end = count.min(next + per_worker);
        next += done;
        if next < end {
            return surface.append_all(next..count, output, budget);
        }
    }
    Ok(())
}

/// Compile `faces` of `surface` in order, ahead of admission, under a
/// private budget of `share` raster-triangle rows, and stop before the
/// first face that fails, whose rows are taken back out. Returns the rows
/// and how many faces made them.
fn compile_faces_ahead(
    surface: &SurfaceFaces<'_, '_>,
    faces: std::ops::Range<usize>,
    share: usize,
) -> (Vec<RasterTriangle>, usize) {
    let rows = u64::try_from(share).unwrap_or(u64::MAX);
    let row_bytes = u64::try_from(std::mem::size_of::<RasterTriangle>()).unwrap_or(u64::MAX);
    let mut budget = PreparationBudget::new(ThreeDPreparationLimits {
        max_raster_triangles: rows,
        max_working_bytes: rows.saturating_mul(row_bytes),
        ..ThreeDPreparationLimits::default()
    });
    let mut output = Vec::new();
    let mut done = 0;
    for index in faces {
        let start = output.len();
        if surface.append(index, &mut output, &mut budget).is_err() {
            output.truncate(start);
            break;
        }
        done += 1;
    }
    (output, done)
}

// Keep the camera-dependent order out of the immutable world mesh. Its
// projection cache already keys the complete frozen camera and source identity,
// so an orbit recompiles the order while an unchanged capture reuses it.
fn surface_face_order(
    mesh: &SurfaceMesh,
    camera_position: Vec3,
    budget: &mut PreparationBudget,
) -> Result<Vec<(f64, usize)>, ThreeDError> {
    let mut order = Vec::new();
    if !mesh.camera_sort_faces || mesh.indices.len() <= 3 {
        return Ok(order);
    }
    let faces = mesh.indices.as_chunks::<3>().0;
    reserve_temporary(budget, &mut order, "surface face ordering", faces.len())?;
    let center = mesh.camera_sort_center.unwrap_or([0.0; 3]);
    let direction = sub(camera_position, center);
    if !finite3(direction) {
        return Err(ThreeDError::NonFinite);
    }
    for (ordinal, triangle) in faces.iter().enumerate() {
        let depth = dot(mesh.vertices[triangle[0] as usize].point, direction);
        if !depth.is_finite() {
            return Err(ThreeDError::NonFinite);
        }
        order.push((if depth == 0.0 { 0.0 } else { depth }, ordinal));
    }
    // The explicit ordinal tie-break gives stable painter order without the
    // unbudgeted scratch allocation of a stable comparison sort.
    order.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(order)
}

/// A run of fewer consecutive dots than this compiles on the calling thread:
/// starting workers would cost more than the dots.
const PARALLEL_DOT_RUN: usize = 2048;

/// The fewest dots a worker compiles ahead.
const DOTS_PER_WORKER: usize = 512;

/// The most workers one run starts.
const MAX_DOT_WORKERS: usize = 64;

/// Compile `draws` in painter order onto `compiled`, whose slots `budget` has
/// already admitted. With `threads` above one, long runs of dots are compiled
/// ahead on worker threads ([`compile_dot_round`]), and so are the faces of a
/// surface with many ([`compile_faces_round`]); every draw, every charge and
/// any error are the sequential compile's.
fn compile_draws<'a>(
    camera: &'a Camera,
    draws: &[ThreeDDraw<'a>],
    budget: &mut PreparationBudget,
    compiled: &mut Vec<CompiledDraw<'a>>,
    clouds: &mut Vec<DotCloudDraw<'a>>,
    threads: usize,
) -> Result<(), ThreeDError> {
    // The camera's constants, once for the job rather than per point.
    let projection = camera.projection();
    let location = camera.location();
    let mut index = 0;
    while index < draws.len() {
        let run = if threads > 1 {
            draws[index..]
                .iter()
                .take_while(|draw| matches!(draw, ThreeDDraw::TrueDot(_)))
                .count()
        } else {
            0
        };
        if run >= PARALLEL_DOT_RUN {
            index += compile_dot_round(
                camera,
                &projection,
                location,
                &draws[index..index + run],
                budget,
                compiled,
                threads,
            )?;
            continue;
        }
        let end = index + run.max(1);
        for &draw in &draws[index..end] {
            compiled.push(match draw {
                ThreeDDraw::Surface(surface) if threads > 1 => {
                    compile_surface_on(camera, &projection, surface, budget, threads)?
                }
                draw => compile_draw(camera, &projection, location, draw, budget, clouds)?,
            });
        }
        index = end;
    }
    Ok(())
}

/// One draw, sequentially. `projection` is `camera.projection()` and
/// `location` is `camera.location()`; a cloud is recorded in `clouds`.
fn compile_draw<'a>(
    camera: &'a Camera,
    projection: &Projection,
    location: Vec3,
    draw: ThreeDDraw<'a>,
    budget: &mut PreparationBudget,
    clouds: &mut Vec<DotCloudDraw<'a>>,
) -> Result<CompiledDraw<'a>, ThreeDError> {
    match draw {
        ThreeDDraw::Vector(vector) => compile_vector(camera, vector, budget),
        ThreeDDraw::Surface(surface) => compile_surface(camera, projection, surface, budget),
        ThreeDDraw::TrueDot(dot) => compile_dot(camera, projection, location, dot, budget),
        ThreeDDraw::DotCloud(cloud) => compile_cloud(cloud, clouds, budget),
    }
}

/// A [`DotCloudDraw`] as the next of `clouds`, compiling nothing
/// ([`ProjectedPrimitive::DotCloud`]). Its dots are refused as
/// [`compile_dot`] would refuse the first refused one of its true dots, and
/// each is counted as the draw row its true dot would take (the cloud's
/// command, already counted, is the first; an empty cloud keeps it).
fn compile_cloud<'a>(
    draw: DotCloudDraw<'a>,
    clouds: &mut Vec<DotCloudDraw<'a>>,
    budget: &mut PreparationBudget,
) -> Result<CompiledDraw<'a>, ThreeDError> {
    // compile_dot_into's checks of each true dot, in its order.
    let shared_finite =
        finite3(draw.shading) && draw.glow_factor.is_finite() && draw.anti_alias_width.is_finite();
    for dot in draw.dots {
        let finite = shared_finite
            && finite3(dot.center)
            && [
                dot.radius,
                dot.color.r,
                dot.color.g,
                dot.color.b,
                dot.color.a,
            ]
            .iter()
            .all(|value| value.is_finite());
        if !finite {
            return Err(ThreeDError::NonFinite);
        }
        if dot.radius < 0.0 {
            return Err(ThreeDError::InvalidRadius);
        }
        if draw.anti_alias_width < 0.0 {
            return Err(ThreeDError::InvalidAntiAliasWidth);
        }
    }
    if let Some(more) = draw.dots.len().checked_sub(1) {
        budget.charge_rows::<CompiledDraw<'a>>(PreparationRows::Draws, more)?;
    }
    clouds
        .try_reserve(1)
        .map_err(|_| ThreeDError::PreparationAllocationFailed {
            resource: "dot clouds",
            requested: u64::try_from(clouds.len()).map_or(u64::MAX, |count| count + 1),
        })?;
    let cloud = clouds.len();
    clouds.push(draw);
    Ok(CompiledDraw {
        primitive: ProjectedPrimitive::DotCloud { cloud },
        depth_test: draw.depth_test,
        bounds: None,
    })
}

/// Compile `dots`, a run of `cloud`'s, as a job on `camera` compiles their
/// true dots ([`DotCloudDraw::true_dot`]), for a route that draws a cloud
/// from its rows: for each dot in order, `emit` gets its compiled draw (its
/// shader and bounds; it holds no rows) and its raster triangles. The rows
/// are counted against `limits` as one job's would be, from zero.
///
/// # Errors
/// As [`compile_dot`] on the true dots: only their rows' limits and
/// allocation, since the job refused their values when it was made.
#[cfg(feature = "metal")]
pub(crate) fn compile_cloud_dots<'a>(
    camera: &'a Camera,
    cloud: &DotCloudDraw<'_>,
    dots: &[CloudDot],
    limits: ThreeDPreparationLimits,
    mut emit: impl FnMut(&CompiledDraw<'a>, &[RasterTriangle]),
) -> Result<(), ThreeDError> {
    let projection = camera.projection();
    let location = camera.location();
    let mut budget = PreparationBudget::new(limits);
    let mut rows = Vec::new();
    for &dot in dots {
        rows.clear();
        let compiled = compile_dot_into(
            camera,
            &projection,
            location,
            cloud.true_dot(dot),
            &mut rows,
            &mut budget,
        )?;
        emit(&compiled, &rows);
    }
    Ok(())
}

/// Compile the first of `dots` (a run of [`ThreeDDraw::TrueDot`]s) onto
/// `compiled`, as many as one round takes, at least one; returns how many.
///
/// The round splits the raster-triangle rows `budget` still admits among its
/// workers in proportion to their dots. Each worker compiles its dots in
/// order, ahead of admission, under a private budget of its share, and stops
/// at its first error, which may be its share running out. Then, in painter
/// order, each dot compiled ahead is admitted one row at a time, exactly as
/// [`compile_dot`] admits its rows. At the first dot not compiled ahead, the
/// dots compiled ahead behind it are dropped and it is compiled here, where
/// the sequential compile meets it; the next round starts after it. Ahead of
/// admission the round holds at most the rows the limits still admit, so the
/// rows held never exceed what they admit.
fn compile_dot_round<'a>(
    camera: &'a Camera,
    projection: &Projection,
    location: Vec3,
    dots: &[ThreeDDraw<'a>],
    budget: &mut PreparationBudget,
    compiled: &mut Vec<CompiledDraw<'a>>,
    threads: usize,
) -> Result<usize, ThreeDError> {
    // True dots record no cloud.
    let clouds = &mut Vec::new();
    let allowance = budget.remaining_rows::<RasterTriangle>(PreparationRows::RasterTriangles);
    // A dot is two triangles unless clipping splits it, so a round takes at
    // most half as many dots as the allowance has rows.
    let count = dots.len().min(allowance / 2);
    let workers = threads.min(count / DOTS_PER_WORKER).min(MAX_DOT_WORKERS);
    if count < PARALLEL_DOT_RUN || workers < 2 {
        // Too few rows left to share out: the rest of the run sequentially.
        for &dot in dots {
            compiled.push(compile_draw(
                camera, projection, location, dot, budget, clouds,
            )?);
        }
        return Ok(dots.len());
    }
    let per_worker = count.div_ceil(workers);
    let start = compiled.len();
    // The slots are the ones `budget` admitted for these draws; an empty
    // slot holds no rows.
    compiled.extend(std::iter::repeat_with(empty_dot_slot).take(count));
    let mut ahead = [0_usize; MAX_DOT_WORKERS];
    std::thread::scope(|scope| {
        let chunks = dots[..count]
            .chunks(per_worker)
            .zip(compiled[start..].chunks_mut(per_worker))
            .enumerate();
        let last = count.div_ceil(per_worker) - 1;
        let mut handles = Vec::new();
        for (worker, (chunk, slots)) in chunks {
            let share = allowance_share(allowance, chunk.len(), count);
            let work = move || {
                let slots = slots;
                compile_dots_ahead(camera, projection, location, chunk, slots, share)
            };
            if worker == last {
                ahead[worker] = work();
            } else if let Ok(handle) = std::thread::Builder::new().spawn_scoped(scope, work) {
                handles.push((worker, handle));
            }
            // A worker that could not start compiled nothing ahead.
        }
        for (worker, handle) in handles {
            match handle.join() {
                Ok(done) => ahead[worker] = done,
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
    });
    #[cfg(test)]
    record_dot_round(&compiled[start..], &ahead, per_worker, allowance);
    let mut offset = 0;
    for (worker, chunk) in dots[..count].chunks(per_worker).enumerate() {
        let done = ahead[worker];
        for slot in &compiled[start + offset..start + offset + done] {
            for _ in 0..slot_triangles(slot) {
                budget.charge_rows::<RasterTriangle>(PreparationRows::RasterTriangles, 1)?;
            }
        }
        if done < chunk.len() {
            let at = offset + done;
            compiled.truncate(start + at);
            compiled.push(compile_draw(
                camera, projection, location, dots[at], budget, clouds,
            )?);
            return Ok(at + 1);
        }
        offset += chunk.len();
    }
    Ok(count)
}

/// The rows a dot worker reserves for a block, at most: about 110 KB, for
/// about 128 dots of two rows. A block a dot outgrows grows.
const DOT_BLOCK_ROWS: usize = 256;

/// Compile `dots` in order into `slots`, ahead of admission, under a private
/// budget of `share` raster-triangle rows; stop at the first error. Returns
/// how many it compiled.
///
/// The dots' rows go into blocks, in order, each dot's a range of its block
/// ([`ProjectedRows::Block`]): one allocation for many dots, where the
/// calling thread's [`compile_dot`] makes one a dot. A block is reserved for
/// at most [`DOT_BLOCK_ROWS`] rows, and no more than the share still admits
/// (two at least). The rows of a dot that fails are taken back out.
fn compile_dots_ahead<'a>(
    camera: &'a Camera,
    projection: &Projection,
    location: Vec3,
    dots: &[ThreeDDraw<'a>],
    slots: &mut [CompiledDraw<'a>],
    share: usize,
) -> usize {
    let rows = u64::try_from(share).unwrap_or(u64::MAX);
    let row_bytes = u64::try_from(std::mem::size_of::<RasterTriangle>()).unwrap_or(u64::MAX);
    let mut budget = PreparationBudget::new(ThreeDPreparationLimits {
        max_raster_triangles: rows,
        max_working_bytes: rows.saturating_mul(row_bytes),
        ..ThreeDPreparationLimits::default()
    });
    let mut block: Vec<RasterTriangle> = Vec::new();
    // Where each dot's rows end in the open block, from the first slot
    // since it was opened.
    let mut ends: Vec<u16> = Vec::new();
    let mut first = 0;
    let mut done = 0;
    while done < slots.len() {
        let Some(&ThreeDDraw::TrueDot(dot)) = dots.get(done) else {
            break;
        };
        if block.capacity() - block.len() < 2 {
            seal_dot_block(&mut block, &ends, &mut slots[first..done]);
            ends.clear();
            first = done;
            let room = budget
                .remaining_rows::<RasterTriangle>(PreparationRows::RasterTriangles)
                .clamp(2, DOT_BLOCK_ROWS);
            if block.try_reserve_exact(room).is_err() {
                break;
            }
        }
        let start = block.len();
        let compiled = compile_dot_into(camera, projection, location, dot, &mut block, &mut budget);
        // These offsets are local to a small worker block. If a dot ever
        // outgrows the offset range, the caller compiles it on the serial path.
        match (compiled, u16::try_from(block.len())) {
            (Ok(compiled), Ok(end)) => {
                slots[done] = compiled;
                ends.push(end);
            }
            _ => {
                block.truncate(start);
                break;
            }
        }
        done += 1;
    }
    seal_dot_block(&mut block, &ends, &mut slots[first..done]);
    done
}

/// Share `block` among `slots`, whose dots compiled their rows into it in
/// order, ending at `ends`: each slot with rows gets its range of the block.
/// An empty block is left as it is, and so are the slots, which hold none.
fn seal_dot_block(block: &mut Vec<RasterTriangle>, ends: &[u16], slots: &mut [CompiledDraw<'_>]) {
    if block.is_empty() {
        return;
    }
    let rows = Arc::new(std::mem::take(block));
    let mut start = 0;
    for (slot, &end) in slots.iter_mut().zip(ends) {
        if end > start
            && let ProjectedPrimitive::Triangles { triangles, .. } = &mut slot.primitive
        {
            *triangles = ProjectedRows::Block {
                rows: Arc::clone(&rows),
                start,
                end,
            };
        }
        start = end;
    }
}

/// A worker's share of `allowance` rows for `dots` of a round's `count`:
/// in proportion, rounded down, so the shares never sum past the allowance.
fn allowance_share(allowance: usize, dots: usize, count: usize) -> usize {
    let share = u128::from(allowance as u64) * dots as u128 / (count.max(1) as u128);
    usize::try_from(share).unwrap_or(0)
}

/// A dot's slot before its worker fills it: no rows.
fn empty_dot_slot<'a>() -> CompiledDraw<'a> {
    ProjectedDraw {
        primitive: ProjectedPrimitive::Triangles {
            triangles: ProjectedRows::Owned(Vec::new()),
            shader: ProjectedShader::Gouraud,
        },
        depth_test: false,
        bounds: None,
    }
}

/// The raster triangles a compiled dot holds.
fn slot_triangles(slot: &CompiledDraw<'_>) -> usize {
    match &slot.primitive {
        ProjectedPrimitive::Triangles { triangles, .. } => triangles.len(),
        ProjectedPrimitive::Vector(_) | ProjectedPrimitive::DotCloud { .. } => 0,
    }
}

// Test record of every round on this thread: (rows compiled ahead,
// allowance, dots compiled ahead, dots in the round). A round records on the
// thread that compiles the job, so concurrent tests do not see each other's.
#[cfg(test)]
thread_local! {
    static DOT_ROUNDS: std::cell::RefCell<Vec<(usize, usize, usize, usize)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

// Test record of every surface round on this thread, as for the dots:
// (allowance, rows compiled ahead, whether every worker compiled all its
// faces).
#[cfg(test)]
thread_local! {
    static FACE_ROUNDS: std::cell::RefCell<Vec<(usize, usize, bool)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn record_dot_round(
    slots: &[CompiledDraw<'_>],
    ahead: &[usize],
    per_worker: usize,
    allowance: usize,
) {
    let mut rows = 0;
    let mut dots = 0;
    for (worker, chunk) in slots.chunks(per_worker).enumerate() {
        dots += ahead[worker];
        rows += chunk[..ahead[worker]]
            .iter()
            .map(slot_triangles)
            .sum::<usize>();
    }
    DOT_ROUNDS.with_borrow_mut(|rounds| rounds.push((rows, allowance, dots, slots.len())));
}

/// `projection` is `camera.projection()` and `location` is
/// `camera.location()`, built once by the job.
fn compile_dot<'a>(
    camera: &'a Camera,
    projection: &Projection,
    location: Vec3,
    draw: TrueDotDraw,
    budget: &mut PreparationBudget,
) -> Result<CompiledDraw<'a>, ThreeDError> {
    let mut rows = Vec::new();
    let mut compiled = compile_dot_into(camera, projection, location, draw, &mut rows, budget)?;
    if let ProjectedPrimitive::Triangles { triangles, .. } = &mut compiled.primitive {
        *triangles = rows.into();
    }
    Ok(compiled)
}

/// [`compile_dot`], appending the dot's rows to `rows`: the draw returned
/// holds none of them. On an error, rows it appended may stay.
fn compile_dot_into<'a>(
    camera: &'a Camera,
    projection: &Projection,
    location: Vec3,
    draw: TrueDotDraw,
    rows: &mut Vec<RasterTriangle>,
    budget: &mut PreparationBudget,
) -> Result<CompiledDraw<'a>, ThreeDError> {
    if !finite3(draw.center)
        || !finite3(draw.shading)
        || ![
            draw.radius,
            draw.glow_factor,
            draw.anti_alias_width,
            draw.is_fixed_in_frame,
            draw.color.r,
            draw.color.g,
            draw.color.b,
            draw.color.a,
        ]
        .iter()
        .all(|value| value.is_finite())
        || draw
            .clip_planes
            .iter()
            .flatten()
            .any(|value| !value.is_finite())
    {
        return Err(ThreeDError::NonFinite);
    }
    if draw.radius < 0.0 {
        return Err(ThreeDError::InvalidRadius);
    }
    if draw.anti_alias_width < 0.0 {
        return Err(ThreeDError::InvalidAntiAliasWidth);
    }
    let [to_camera, right, up] = dot_billboard_axes(location, draw.center, draw.radius);
    let corner = |i: f64, j: f64| WorldVertex {
        attributes: Attributes {
            world: add(draw.center, add(mul(right, i), mul(up, j))),
            normal: to_camera,
            color: rgba_array(draw.color),
            uv: [i, j],
            opacity: 1.0,
        },
    };
    // Geometry-shader triangle-strip order: (-1,-1),(-1,1),(1,-1),(1,1).
    let corners = [
        corner(-1.0, -1.0),
        corner(-1.0, 1.0),
        corner(1.0, -1.0),
        corner(1.0, 1.0),
    ];
    let start = rows.len();
    // A shrinking dot reaches radius zero during ordinary animation. Keep
    // its draw slot (projection rebinding preserves draw order), but emit no
    // triangles or depth writes. In particular, never divide its AA width by
    // zero or send a degenerate billboard through clipping.
    if draw.radius > 0.0 {
        append_dot_billboard(
            camera,
            projection,
            &corners,
            draw.is_fixed_in_frame,
            draw.clip_planes,
            rows,
            budget,
        )?;
    }
    Ok(CompiledDraw {
        bounds: union_bounds(&rows[start..]),
        primitive: CompiledPrimitive::Triangles {
            triangles: ProjectedRows::Owned(Vec::new()),
            shader: Shader::Dot {
                center: draw.center,
                radius: draw.radius,
                color: draw.color,
                glow_factor: draw.glow_factor,
                shading: draw.shading,
                to_camera,
                scaled_aa_width: if draw.radius > 0.0 {
                    draw.anti_alias_width * camera.pixel_size() / draw.radius
                } else {
                    0.0
                },
                light_position: camera.light_source_position(),
                camera_position: location,
            },
        },
        depth_test: draw.depth_test,
    })
}

/// `projection` is `camera.projection()`.
fn append_clipped_triangle(
    camera: &Camera,
    projection: &Projection,
    triangle: &[WorldVertex; 3],
    fixed: f64,
    clip_planes: [[f64; 4]; 4],
    output: &mut Vec<RasterTriangle>,
    budget: &mut PreparationBudget,
) -> Result<(), ThreeDError> {
    // A clipping pass over a polygon whose every vertex is inside its plane
    // returns that polygon unchanged and in order, so a triangle inside every
    // active plane leaves the clipper as itself. Skip the clipper for those
    // (most of a mesh): the bytes are the clipper's. A pass over a polygon
    // whose every vertex is outside its plane returns nothing, so a triangle
    // the clipper's passes leave unchanged up to a plane it is wholly outside
    // leaves the clipper empty (off-screen dots): skip the clipper for those
    // too.
    match unclipped(projection, triangle, fixed, clip_planes) {
        Ok(projected) => {
            if let Some(triangle) = raster_triangle(projected, camera.pixel_shape()) {
                budget.reserve_rows(output, PreparationRows::RasterTriangles, 1)?;
                output.push(triangle);
            }
            Ok(())
        }
        Err(Clipper::Empty) => Ok(()),
        Err(Clipper::Needed) => append_clipped_polygon(
            camera,
            projection,
            triangle,
            fixed,
            clip_planes,
            output,
            budget,
        ),
    }
}

/// A dot's billboard, its `corners` in triangle-strip order, appended as
/// [`append_clipped_triangle`] appends its two triangles, `[0, 1, 2]` and
/// then `[2, 1, 3]`: the same rows in the same order, the same error, and
/// the same budget. Both triangles share corners 1 and 2, and a corner's
/// projection and its place on the screen depend on the corner alone, so
/// each corner is projected, and taken to the screen, once for both. A
/// triangle the clipper must cut still goes to [`append_clipped_polygon`]
/// from its world vertices.
///
/// `projection` is `camera.projection()`.
fn append_dot_billboard(
    camera: &Camera,
    projection: &Projection,
    corners: &[WorldVertex; 4],
    fixed: f64,
    clip_planes: [[f64; 4]; 4],
    output: &mut Vec<RasterTriangle>,
    budget: &mut PreparationBudget,
) -> Result<(), ThreeDError> {
    // Which corners are inside every active world plane, by the world
    // clipper's own distance ([`unclipped`]).
    let mut kept = [true; 4];
    for plane in clip_planes {
        if plane[..3].iter().all(|value| *value == 0.0) {
            continue;
        }
        for (corner, kept) in corners.iter().zip(&mut kept) {
            let point = corner.attributes.world;
            *kept &=
                inside(point[0] * plane[0] + point[1] * plane[1] + point[2] * plane[2] + plane[3]);
        }
    }
    let clips = corners.map(|corner| projection.project(corner.attributes.world, fixed).clip);
    // Taken to the screen when a triangle first needs them: none of an
    // off-screen dot's are.
    let mut raster = None;
    for indices in [[0, 1, 2], [2, 1, 3]] {
        let unclipped = if indices.iter().all(|&corner| kept[corner]) {
            homogeneous_clipper(indices.map(|corner| clips[corner]))
        } else {
            Err(Clipper::Needed)
        };
        match unclipped {
            Ok(()) => {
                let raster = raster.get_or_insert_with(|| {
                    std::array::from_fn::<_, 4, _>(|corner| {
                        raster_vertex(
                            ProjectedVertex {
                                attributes: corners[corner].attributes,
                                clip: clips[corner],
                            },
                            camera.pixel_shape(),
                        )
                    })
                });
                if let [Some(a), Some(b), Some(c)] = indices.map(|corner| raster[corner])
                    && let Some(triangle) = rasterized_triangle([a, b, c])
                {
                    budget.reserve_rows(output, PreparationRows::RasterTriangles, 1)?;
                    output.push(triangle);
                }
            }
            Err(Clipper::Empty) => {}
            Err(Clipper::Needed) => append_clipped_polygon(
                camera,
                projection,
                &indices.map(|corner| corners[corner]),
                fixed,
                clip_planes,
                output,
                budget,
            )?,
        }
    }
    Ok(())
}

/// `distance`'s side as the clippers decide it: on the plane is inside, and
/// NaN is outside.
fn inside(distance: f64) -> bool {
    distance >= 0.0
}

/// What the clipper would do with a triangle it does not return unchanged,
/// decided without running it.
#[derive(Debug)]
enum Clipper {
    /// Every vertex is inside every active world plane, and at the first
    /// homogeneous plane (in the clipper's order) not holding all three
    /// inside, all three are outside: the clipper returns nothing.
    Empty,
    /// Anything else: only the clipper can tell.
    Needed,
}

/// The distance to homogeneous clip plane `plane` (0 to 5, the clipper's
/// order: left, right, bottom, top, near, far) of a clip-space point.
fn homogeneous_distance([x, y, z, w]: [f64; 4], plane: usize) -> f64 {
    match plane {
        0 => x + w,
        1 => w - x,
        2 => y + w,
        3 => w - y,
        4 => z + w,
        _ => w - z,
    }
}

/// `triangle` projected, if every vertex is inside every active world plane
/// (by the world clipper's own distance) and inside the whole homogeneous clip
/// volume (by the projected clipper's), as the clipper would return it;
/// otherwise what the clipper would do, as [`Clipper`] says.
fn unclipped(
    projection: &Projection,
    triangle: &[WorldVertex; 3],
    fixed: f64,
    clip_planes: [[f64; 4]; 4],
) -> Result<[ProjectedVertex; 3], Clipper> {
    for plane in clip_planes {
        if plane[..3].iter().all(|value| *value == 0.0) {
            continue;
        }
        for vertex in triangle {
            let point = vertex.attributes.world;
            if !inside(point[0] * plane[0] + point[1] * plane[1] + point[2] * plane[2] + plane[3]) {
                return Err(Clipper::Needed);
            }
        }
    }
    let projected = triangle.map(|vertex| ProjectedVertex {
        clip: projection.project(vertex.attributes.world, fixed).clip,
        attributes: vertex.attributes,
    });
    homogeneous_clipper(projected.map(|vertex| vertex.clip))?;
    Ok(projected)
}

/// What the six homogeneous clipping passes would do with a triangle whose
/// vertices are at `clips` in clip space: return it unchanged (`Ok`), return
/// nothing, or something only they can tell, as [`Clipper`] says.
fn homogeneous_clipper(clips: [[f64; 4]; 3]) -> Result<(), Clipper> {
    for plane in 0..6 {
        let inside_count = clips
            .iter()
            .filter(|&&clip| inside(homogeneous_distance(clip, plane)))
            .count();
        match inside_count {
            3 => {}
            0 => return Err(Clipper::Empty),
            _ => return Err(Clipper::Needed),
        }
    }
    Ok(())
}

/// The general path: clip against every active world plane, project, clip
/// against the six homogeneous planes, and fan the polygon into triangles.
fn append_clipped_polygon(
    camera: &Camera,
    projection: &Projection,
    triangle: &[WorldVertex; 3],
    fixed: f64,
    clip_planes: [[f64; 4]; 4],
    output: &mut Vec<RasterTriangle>,
    budget: &mut PreparationBudget,
) -> Result<(), ThreeDError> {
    const MAX_CLIPPED_POLYGON_VERTICES: usize = 3 + 4 + 6;

    let mut polygon = [triangle[0]; MAX_CLIPPED_POLYGON_VERTICES];
    polygon[..3].copy_from_slice(triangle);
    let mut polygon_len = 3;
    for plane in clip_planes {
        if plane[..3].iter().all(|value| *value == 0.0) {
            continue;
        }
        (polygon, polygon_len) = clip_world_polygon(&polygon[..polygon_len], |vertex| {
            let point = vertex.attributes.world;
            point[0] * plane[0] + point[1] * plane[1] + point[2] * plane[2] + plane[3]
        })?;
        if polygon_len < 3 {
            return Ok(());
        }
    }

    let first = ProjectedVertex {
        clip: projection.project(polygon[0].attributes.world, fixed).clip,
        attributes: polygon[0].attributes,
    };
    let mut projected = [first; MAX_CLIPPED_POLYGON_VERTICES];
    for (slot, vertex) in projected[..polygon_len]
        .iter_mut()
        .zip(&polygon[..polygon_len])
    {
        *slot = ProjectedVertex {
            clip: projection.project(vertex.attributes.world, fixed).clip,
            attributes: vertex.attributes,
        };
    }
    let mut projected_len = polygon_len;
    for plane in 0..6 {
        (projected, projected_len) =
            clip_projected_polygon(&projected[..projected_len], |vertex| {
                homogeneous_distance(vertex.clip, plane)
            })?;
        if projected_len < 3 {
            return Ok(());
        }
    }
    let first = projected[0];
    for index in 1..projected_len - 1 {
        let vertices = [first, projected[index], projected[index + 1]];
        if let Some(triangle) = raster_triangle(vertices, camera.pixel_shape()) {
            budget.reserve_rows(output, PreparationRows::RasterTriangles, 1)?;
            output.push(triangle);
        }
    }
    Ok(())
}

fn clip_world_polygon(
    input: &[WorldVertex],
    distance: impl Fn(&WorldVertex) -> f64,
) -> Result<([WorldVertex; 13], usize), ThreeDError> {
    let Some(mut previous) = input.last().copied() else {
        return Err(ThreeDError::PreparationSizeOverflow {
            resource: "world clipping polygon",
        });
    };
    let mut output = [previous; 13];
    let mut output_len = 0;
    let mut previous_distance = distance(&previous);
    for &current in input {
        let current_distance = distance(&current);
        let previous_inside = previous_distance >= 0.0;
        let current_inside = current_distance >= 0.0;
        if previous_inside != current_inside {
            let alpha = previous_distance / (previous_distance - current_distance);
            push_fixed(
                &mut output,
                &mut output_len,
                WorldVertex {
                    attributes: previous.attributes.lerp(current.attributes, alpha),
                },
                "world clipping polygon",
            )?;
        }
        if current_inside {
            push_fixed(
                &mut output,
                &mut output_len,
                current,
                "world clipping polygon",
            )?;
        }
        previous = current;
        previous_distance = current_distance;
    }
    Ok((output, output_len))
}

fn clip_projected_polygon(
    input: &[ProjectedVertex],
    distance: impl Fn(&ProjectedVertex) -> f64,
) -> Result<([ProjectedVertex; 13], usize), ThreeDError> {
    let Some(mut previous) = input.last().copied() else {
        return Err(ThreeDError::PreparationSizeOverflow {
            resource: "projected clipping polygon",
        });
    };
    let mut output = [previous; 13];
    let mut output_len = 0;
    let mut previous_distance = distance(&previous);
    for &current in input {
        let current_distance = distance(&current);
        let previous_inside = previous_distance >= 0.0;
        let current_inside = current_distance >= 0.0;
        if previous_inside != current_inside {
            let alpha = previous_distance / (previous_distance - current_distance);
            push_fixed(
                &mut output,
                &mut output_len,
                previous.lerp(current, alpha),
                "projected clipping polygon",
            )?;
        }
        if current_inside {
            push_fixed(
                &mut output,
                &mut output_len,
                current,
                "projected clipping polygon",
            )?;
        }
        previous = current;
        previous_distance = current_distance;
    }
    Ok((output, output_len))
}

fn push_fixed<T: Copy, const N: usize>(
    output: &mut [T; N],
    len: &mut usize,
    value: T,
    resource: &'static str,
) -> Result<(), ThreeDError> {
    let Some(slot) = output.get_mut(*len) else {
        return Err(ThreeDError::PreparationSizeOverflow { resource });
    };
    *slot = value;
    *len += 1;
    Ok(())
}

fn raster_triangle(
    vertices: [ProjectedVertex; 3],
    resolution: (u32, u32),
) -> Option<RasterTriangle> {
    let [a, b, c] = vertices;
    rasterized_triangle([
        raster_vertex(a, resolution)?,
        raster_vertex(b, resolution)?,
        raster_vertex(c, resolution)?,
    ])
}

/// `vertex` on the screen, as [`raster_triangle`] takes each of a
/// triangle's vertices there; `None` when its `w` is not positive or not
/// finite, which refuses any triangle it is a vertex of.
fn raster_vertex(vertex: ProjectedVertex, resolution: (u32, u32)) -> Option<RasterVertex> {
    let w = vertex.clip[3];
    if w <= 0.0 || !w.is_finite() {
        return None;
    }
    let inverse_w = 1.0 / w;
    let ndc_x = vertex.clip[0] * inverse_w;
    let ndc_y = vertex.clip[1] * inverse_w;
    Some(RasterVertex {
        attributes: vertex.attributes,
        screen: [
            0.5 * (ndc_x + 1.0) * f64::from(resolution.0),
            0.5 * (1.0 - ndc_y) * f64::from(resolution.1),
        ],
        inverse_w,
        ndc_z: vertex.clip[2] * inverse_w,
    })
}

/// The triangle of three vertices on the screen, as [`raster_triangle`]
/// makes it: `None` when its area is zero or not finite; otherwise with a
/// positive area, its last two vertices swapped if they must be, and its
/// screen bounds.
fn rasterized_triangle(mut raster: [RasterVertex; 3]) -> Option<RasterTriangle> {
    let area = orient(raster[0].screen, raster[1].screen, raster[2].screen);
    if area == 0.0 || !area.is_finite() {
        return None;
    }
    if area < 0.0 {
        raster.swap(1, 2);
    }
    let mut bounds = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for vertex in raster {
        bounds[0] = bounds[0].min(vertex.screen[0]);
        bounds[1] = bounds[1].min(vertex.screen[1]);
        bounds[2] = bounds[2].max(vertex.screen[0]);
        bounds[3] = bounds[3].max(vertex.screen[1]);
    }
    Some(RasterTriangle {
        vertices: raster,
        bounds,
    })
}

fn union_bounds(triangles: &[RasterTriangle]) -> Option<[f64; 4]> {
    let mut output: Option<[f64; 4]> = None;
    for triangle in triangles {
        output = Some(match output {
            None => triangle.bounds,
            Some(bounds) => [
                bounds[0].min(triangle.bounds[0]),
                bounds[1].min(triangle.bounds[1]),
                bounds[2].max(triangle.bounds[2]),
                bounds[3].max(triangle.bounds[3]),
            ],
        });
    }
    output
}

fn bounds_intersect(bounds: Option<[f64; 4]>, rectangle: [u32; 4]) -> bool {
    let Some(bounds) = bounds else {
        return false;
    };
    bounds[2] >= f64::from(rectangle[0])
        && bounds[3] >= f64::from(rectangle[1])
        && bounds[0] <= f64::from(rectangle[2])
        && bounds[1] <= f64::from(rectangle[3])
}

fn tile_span_count(bounds: Option<[f64; 4]>, viewport: (u32, u32), tile: u32) -> u64 {
    let Some([x0, y0, x1, y1]) = tile_span(bounds, viewport, tile) else {
        return 0;
    };
    u64::from(x1 - x0 + 1) * u64::from(y1 - y0 + 1)
}

/// Inclusive tile coordinates matching bounds_intersect's closed rectangle
/// convention. A bound exactly on an interior tile edge belongs to both
/// neighboring tiles; viewport-edge contact belongs to its final tile.
fn tile_span(bounds: Option<[f64; 4]>, viewport: (u32, u32), tile: u32) -> Option<[u32; 4]> {
    let [min_x, min_y, max_x, max_y] = bounds?;
    if ![min_x, min_y, max_x, max_y]
        .iter()
        .all(|value| value.is_finite())
        || viewport.0 == 0
        || viewport.1 == 0
    {
        return None;
    }
    let axis_span = |min: f64, max: f64, extent: u32| -> Option<(u32, u32)> {
        if max < 0.0 || min > f64::from(extent) || min > max {
            return None;
        }
        let tile = tile.max(1);
        let tiles = extent.div_ceil(tile);
        let first = if min <= 0.0 {
            0
        } else {
            ((min / f64::from(tile)).ceil() as u32).saturating_sub(1)
        }
        .min(tiles - 1);
        let last = if max <= 0.0 {
            0
        } else {
            (max / f64::from(tile)).floor() as u32
        }
        .min(tiles - 1);
        Some((first, last))
    };
    let (x0, x1) = axis_span(min_x, max_x, viewport.0)?;
    let (y0, y1) = axis_span(min_y, max_y, viewport.1)?;
    Some([x0, y0, x1, y1])
}

fn orient(a: [f64; 2], b: [f64; 2], point: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (point[1] - a[1]) - (b[1] - a[1]) * (point[0] - a[0])
}

// Screen y grows downward. Under the positive-area winding normalized by
// `raster_triangle`, top edges run left-to-right and left edges run upward.
// Making only those edges inclusive is the half-open top-left rule: two
// adjacent triangles cover a shared sample exactly once.
fn is_top_left_edge(start: [f64; 2], end: [f64; 2]) -> bool {
    let dx = end[0] - start[0];
    let dy = end[1] - start[1];
    dy < 0.0 || (dy == 0.0 && dx > 0.0)
}

fn edge_covers_point(start: [f64; 2], end: [f64; 2], point: [f64; 2], weight: f64) -> bool {
    // Reversed edges must use the same subtraction anchor. Evaluating each
    // direction independently can round one to zero and the other negative,
    // leaving a crack, or make both triangles cover a translucent sample.
    // Reuse the existing determinant when its endpoints are already ordered;
    // otherwise evaluate that same canonical edge and negate its result.
    let coverage = if start[0] < end[0] || (start[0] == end[0] && start[1] <= end[1]) {
        weight
    } else {
        -orient(end, start, point)
    };
    coverage > 0.0 || (coverage == 0.0 && is_top_left_edge(start, end))
}

fn barycentric(triangle: &RasterTriangle, point: [f64; 2]) -> Option<[f64; 3]> {
    let [a, b, c] = triangle.vertices.map(|vertex| vertex.screen);
    let area = orient(a, b, c);
    let weights = [
        orient(b, c, point),
        orient(c, a, point),
        orient(a, b, point),
    ];
    let edges = [(b, c), (c, a), (a, b)];
    if weights
        .into_iter()
        .zip(edges)
        .any(|(weight, (start, end))| !edge_covers_point(start, end, point, weight))
    {
        return None;
    }
    // Coverage alone uses canonical edge signs. Preserve the established
    // interpolation arithmetic, including its bits at ordinary interior pixels.
    Some([weights[0] / area, weights[1] / area, weights[2] / area])
}

fn perspective_attributes(
    triangle: &RasterTriangle,
    barycentric: [f64; 3],
) -> Option<(Attributes, f64)> {
    let mut denominator = 0.0;
    let mut corrected = [0.0; 3];
    for index in 0..3 {
        corrected[index] = barycentric[index] * triangle.vertices[index].inverse_w;
        denominator += corrected[index];
    }
    if denominator == 0.0 || !denominator.is_finite() {
        return None;
    }
    for value in &mut corrected {
        *value /= denominator;
    }
    let mut attributes = Attributes {
        world: [0.0; 3],
        normal: [0.0; 3],
        color: [0.0; 4],
        uv: [0.0; 2],
        opacity: 0.0,
    };
    let mut ndc_z = 0.0;
    for index in 0..3 {
        let vertex = triangle.vertices[index];
        let weight = corrected[index];
        for component in 0..3 {
            attributes.world[component] += vertex.attributes.world[component] * weight;
            attributes.normal[component] += vertex.attributes.normal[component] * weight;
        }
        for component in 0..4 {
            attributes.color[component] += vertex.attributes.color[component] * weight;
        }
        for component in 0..2 {
            attributes.uv[component] += vertex.attributes.uv[component] * weight;
        }
        attributes.opacity += vertex.attributes.opacity * weight;
        // Window-space depth is affine in screen barycentrics.
        ndc_z += vertex.ndc_z * barycentric[index];
    }
    Some((attributes, 0.5 * (ndc_z + 1.0)))
}

fn bezier_point(control: [Vec3; 3], t: f64) -> Vec3 {
    let u = 1.0 - t;
    std::array::from_fn(|axis| {
        u * u * control[0][axis] + 2.0 * u * t * control[1][axis] + t * t * control[2][axis]
    })
}

fn bezier_tangent(control: [Vec3; 3], t: f64) -> Vec3 {
    add(
        mul(sub(control[1], control[0]), 2.0 * (1.0 - t)),
        mul(sub(control[2], control[1]), 2.0 * t),
    )
}

#[cfg(test)]
fn projected_half_widths(
    camera: &Camera,
    style: &Style,
    flat_normal: Vec3,
    world: [Vec3; 3],
    t: f64,
    s: f64,
) -> [f64; 2] {
    let width = style.stroke_width_at(s);
    projected_half_widths_for(camera, style, flat_normal, world, t, f64::from(width))
}

fn stroke_frame(
    camera: &Camera,
    style: &Style,
    flat_normal: Vec3,
    world: [Vec3; 3],
    t: f64,
) -> Option<(Vec3, Vec3, Vec3)> {
    let point = bezier_point(world, t);
    let tangent = bezier_tangent(world, t);
    let flat = style.flat_stroke || style.is_fixed_in_frame != 0.0;
    let construction_normal = if flat {
        flat_normal
    } else {
        normalize(sub(camera.location(), point)).unwrap_or([0.0, 0.0, 1.0])
    };
    let tangent = if flat {
        tangent
    } else {
        sub(
            tangent,
            mul(construction_normal, dot(tangent, construction_normal)),
        )
    };
    let step = normalize(cross(construction_normal, tangent))?;
    let plane_normal = normalize(cross(tangent, step)).unwrap_or(construction_normal);
    Some((point, step, plane_normal))
}

fn stroke_half_world(camera: &Camera, style: &Style, width_units: f64) -> f64 {
    // Pinned Reference stroke/vert.glsl:
    // 0.01 * width * mix(frame_scale, 1, scale_stroke_with_zoom).
    let zoom = if style.scale_stroke_with_zoom {
        1.0
    } else {
        camera.frame().scale()
    };
    0.5 * width_units * fmn_core::constants::STROKE_WIDTH_CONVERSION * zoom
}

#[cfg(test)]
fn projected_half_widths_for(
    camera: &Camera,
    style: &Style,
    flat_normal: Vec3,
    world: [Vec3; 3],
    t: f64,
    width_units: f64,
) -> [f64; 2] {
    if width_units <= 0.0 {
        return [0.0; 2];
    }
    let Some((point, step, _)) = stroke_frame(camera, style, flat_normal, world, t) else {
        return [0.0; 2];
    };
    let half_world = stroke_half_world(camera, style, width_units);
    let Some(center) = camera
        .project(point, style.is_fixed_in_frame)
        .pixel(camera.pixel_shape())
    else {
        return [0.0; 2];
    };
    let plus = camera
        .project(add(point, mul(step, half_world)), style.is_fixed_in_frame)
        .pixel(camera.pixel_shape());
    let minus = camera
        .project(sub(point, mul(step, half_world)), style.is_fixed_in_frame)
        .pixel(camera.pixel_shape());
    [
        plus.map_or(0.0, |pixel| {
            (fmn_dmath::powi(pixel[0] - center[0], 2) + fmn_dmath::powi(pixel[1] - center[1], 2))
                .sqrt()
        }),
        minus.map_or(0.0, |pixel| {
            (fmn_dmath::powi(pixel[0] - center[0], 2) + fmn_dmath::powi(pixel[1] - center[1], 2))
                .sqrt()
        }),
    ]
}

fn projected_width_toward(
    camera: &Camera,
    style: &Style,
    flat_normal: Vec3,
    position: CurvePosition,
    point: [f64; 2],
    width_units: Option<f64>,
) -> f64 {
    let width_units = width_units.unwrap_or_else(|| f64::from(style.stroke_width_at(position.s)));
    if width_units <= 0.0 {
        return 0.0;
    }
    let Some((world, step, _)) =
        stroke_frame(camera, style, flat_normal, position.world, position.t)
    else {
        return 0.0;
    };
    let Some(center) = camera
        .project(world, style.is_fixed_in_frame)
        .pixel(camera.pixel_shape())
    else {
        return 0.0;
    };
    let half_world = stroke_half_world(camera, style, width_units);
    let plus = camera
        .project(add(world, mul(step, half_world)), style.is_fixed_in_frame)
        .pixel(camera.pixel_shape());
    let minus = camera
        .project(sub(world, mul(step, half_world)), style.is_fixed_in_frame)
        .pixel(camera.pixel_shape());
    let widths = [
        plus.map_or(0.0, |pixel| {
            (fmn_dmath::powi(pixel[0] - center[0], 2) + fmn_dmath::powi(pixel[1] - center[1], 2))
                .sqrt()
        }),
        minus.map_or(0.0, |pixel| {
            (fmn_dmath::powi(pixel[0] - center[0], 2) + fmn_dmath::powi(pixel[1] - center[1], 2))
                .sqrt()
        }),
    ];
    let query = [point[0] - center[0], point[1] - center[1]];
    let plus_direction = plus
        .map(|pixel| [pixel[0] - center[0], pixel[1] - center[1]])
        .or_else(|| minus.map(|pixel| [center[0] - pixel[0], center[1] - pixel[1]]));
    if plus_direction
        .is_some_and(|direction| query[0] * direction[0] + query[1] * direction[1] >= 0.0)
    {
        widths[0]
    } else {
        widths[1]
    }
}

#[derive(Debug, Clone, Copy)]
struct VectorNearest {
    distance: f64,
    s: f64,
    t: f64,
    curve: usize,
    world: Vec3,
    depth: f64,
}

#[derive(Debug, Clone, Copy)]
struct VectorFragment {
    source: LinearRgba,
    depth: f32,
}

#[derive(Debug, Clone, Copy)]
struct VectorSample {
    fill: Option<VectorFragment>,
    stroke: Option<VectorFragment>,
    stroke_behind: bool,
}

fn nearest_on_vector_curve(
    camera: &Camera,
    vector: &CompiledVector,
    curve: usize,
    point: [f64; 2],
) -> VectorNearest {
    let curve_piece = &vector.curves[curve];
    let near = fmn_geom::distance::nearest_on_quadratic(
        curve_piece.screen.p0,
        curve_piece.screen.p1,
        curve_piece.screen.p2,
        [point[0], point[1], 0.0],
    );
    let total = fmn_geom::arclength::quadratic_arc_length(
        curve_piece.world[0],
        curve_piece.world[1],
        curve_piece.world[2],
    );
    let fraction = if total > 0.0 {
        let partial = fmn_geom::bezier::partial_quadratic(&curve_piece.world, 0.0, near.t);
        (fmn_geom::arclength::quadratic_arc_length(partial[0], partial[1], partial[2]) / total)
            .clamp(0.0, 1.0)
    } else {
        0.0
    };
    let s = curve_piece.screen.s0 + (curve_piece.screen.s1 - curve_piece.screen.s0) * fraction;
    let world = bezier_point(curve_piece.world, near.t);
    let depth = camera
        .project(world, vector.style.is_fixed_in_frame)
        .pixel(camera.pixel_shape())
        .map_or(1.0, |pixel| pixel[2]);
    VectorNearest {
        distance: near.distance,
        s,
        t: near.t,
        curve,
        world,
        depth,
    }
}

fn vector_nearest(
    camera: &Camera,
    vector: &CompiledVector,
    point: [f64; 2],
) -> Option<VectorNearest> {
    let mut best: Option<VectorNearest> = None;
    for curve in 0..vector.curves.len() {
        let nearest = nearest_on_vector_curve(camera, vector, curve, point);
        if best.is_some_and(|current| nearest.distance >= current.distance) {
            continue;
        }
        best = Some(nearest);
    }
    best
}

/// One curve's stroke excess at `point`: screen distance minus the projected
/// half-width toward the point.
fn stroke_candidate(
    camera: &Camera,
    vector: &CompiledVector,
    curve_index: usize,
    point: [f64; 2],
) -> (f64, VectorNearest) {
    let mut nearest = nearest_on_vector_curve(camera, vector, curve_index, point);
    nearest.s = vector
        .style
        .stroke_endpoint_parameter(nearest.s, nearest.t == 1.0);
    let curve = &vector.curves[curve_index];
    let half_width = projected_width_toward(
        camera,
        &vector.style,
        vector.normal,
        CurvePosition {
            world: curve.world,
            t: nearest.t,
            s: nearest.s,
        },
        point,
        None,
    );
    (nearest.distance - half_width, nearest)
}

/// The defining search: the first curve, in index order, of least excess.
fn scanned_stroke_nearest(
    camera: &Camera,
    vector: &CompiledVector,
    point: [f64; 2],
) -> Option<(f64, VectorNearest)> {
    let mut best: Option<(f64, VectorNearest)> = None;
    for curve_index in 0..vector.curves.len() {
        let (excess, nearest) = stroke_candidate(camera, vector, curve_index, point);
        if best.is_none_or(|(current, _)| excess < current) {
            best = Some((excess, nearest));
        }
    }
    best
}

enum StrokeSearch {
    /// The scan's exact answer.
    Nearest(f64, VectorNearest),
    /// Every curve's excess is at least half the AA ramp and no join can
    /// lower it, so the stroke covers nothing here.
    Uncovered,
    /// The bins cannot decide; scan.
    Scan,
}

/// [`scanned_stroke_nearest`] over the curves [`CurveBins`] places near
/// `point`.
///
/// An unvisited curve's control box misses the square of half-size `radius`
/// around the point, so its screen distance exceeds `radius`, and its
/// projected half-width is at most the reach inside `radius`: its excess is at
/// least half the AA ramp. Hence:
/// - a visited excess below half the ramp beats every unvisited curve, and the
///   least (excess, index) pair among the visited is the scan's first least
///   excess;
/// - otherwise the least excess anywhere is at least half the ramp. Round,
///   bevel and auto joins never lower it, and `aa_coverage` of it is exactly
///   zero, which every caller treats as no stroke; only a miter wedge
///   containing the point can lower it, and that case scans.
///
/// Curve 0 is always visited: the scan keeps a NaN-excess first curve, so any
/// NaN also scans. A point whose square leaves the binned extent (outside the
/// viewport) scans too.
fn binned_stroke_nearest(
    camera: &Camera,
    vector: &CompiledVector,
    bins: &CurveBins,
    point: [f64; 2],
) -> StrokeSearch {
    let low = [point[0] - bins.radius, point[1] - bins.radius];
    let high = [point[0] + bins.radius, point[1] + bins.radius];
    if !(low[0] >= bins.origin[0]
        && low[1] >= bins.origin[1]
        && high[0] <= bins.limit[0]
        && high[1] <= bins.limit[1])
    {
        return StrokeSearch::Scan;
    }
    let mut best = stroke_candidate(camera, vector, 0, point);
    if best.0.is_nan() {
        return StrokeSearch::Scan;
    }
    let first = bins.bin_of(low);
    let last = bins.bin_of(high);
    for y in first[1]..=last[1] {
        for x in first[0]..=last[0] {
            let bin = (y * bins.columns + x) as usize;
            let members = &bins.entries[bins.starts[bin] as usize..bins.starts[bin + 1] as usize];
            for &member in members {
                let curve = member as usize;
                let range = bins.ranges[curve];
                // Visit each curve once: at the first bin it shares with the
                // query square.
                if curve == 0 || x != range[0].max(first[0]) || y != range[1].max(first[1]) {
                    continue;
                }
                let (excess, nearest) = stroke_candidate(camera, vector, curve, point);
                if excess.is_nan() {
                    return StrokeSearch::Scan;
                }
                if excess < best.0 || (excess == best.0 && curve < best.1.curve) {
                    best = (excess, nearest);
                }
            }
        }
    }
    if best.0 < 0.5 * aa_ramp_width(&vector.style) {
        return StrokeSearch::Nearest(best.0, best.1);
    }
    if vector.style.joint_type == fmn_mobject::JointType::Miter
        && vector.joins.iter().any(|wedge| wedge.contains(point))
    {
        return StrokeSearch::Scan;
    }
    StrokeSearch::Uncovered
}

fn vector_stroke_sample(
    camera: &Camera,
    vector: &CompiledVector,
    point: [f64; 2],
) -> Option<(f64, f64, Vec3, f64)> {
    if !vector.draws_stroke {
        return None;
    }
    let search = vector.bins.as_ref().map_or(StrokeSearch::Scan, |bins| {
        binned_stroke_nearest(camera, vector, bins, point)
    });
    let (round_excess, nearest) = match search {
        StrokeSearch::Nearest(excess, nearest) => (excess, nearest),
        StrokeSearch::Uncovered => return None,
        StrokeSearch::Scan => scanned_stroke_nearest(camera, vector, point)?,
    };
    let curve = &vector.curves[nearest.curve];
    let excess =
        crate::stroke::apply_joins(round_excess, &vector.joins, vector.style.joint_type, point);
    let coverage = aa_coverage(excess, f64::from(vector.style.anti_alias_width));
    let fragment_world = stroke_frame(camera, &vector.style, vector.normal, curve.world, nearest.t)
        .and_then(|(_, _, plane_normal)| {
            let plane = [
                plane_normal[0],
                plane_normal[1],
                plane_normal[2],
                -dot(plane_normal, nearest.world),
            ];
            world_on_vector_plane(camera, point, vector.style.is_fixed_in_frame, plane)
        })
        .unwrap_or(nearest.world);
    let projected = camera.project(fragment_world, vector.style.is_fixed_in_frame);
    if !projected.inside_clip_volume()
        || vector.style.clip_planes.iter().any(|plane| {
            projected
                .user_clip_distance(*plane)
                .is_some_and(|distance| distance < 0.0)
        })
    {
        return None;
    }
    let depth = projected
        .pixel(camera.pixel_shape())
        .map_or(nearest.depth, |pixel| pixel[2]);
    Some((coverage, nearest.s, fragment_world, depth))
}

fn solve_three_by_three(mut matrix: [[f64; 4]; 3]) -> Option<Vec3> {
    for pivot in 0..3 {
        let row = (pivot..3)
            .max_by(|&a, &b| matrix[a][pivot].abs().total_cmp(&matrix[b][pivot].abs()))?;
        matrix.swap(pivot, row);
        let divisor = matrix[pivot][pivot];
        if divisor.abs() <= 1e-14 || !divisor.is_finite() {
            return None;
        }
        for value in &mut matrix[pivot][pivot..] {
            *value /= divisor;
        }
        let pivot_row = matrix[pivot];
        for (target, row) in matrix.iter_mut().enumerate() {
            if target == pivot {
                continue;
            }
            let factor = row[pivot];
            for (value, pivot_value) in row[pivot..].iter_mut().zip(&pivot_row[pivot..]) {
                *value -= factor * pivot_value;
            }
        }
    }
    Some([matrix[0][3], matrix[1][3], matrix[2][3]])
}

fn world_on_vector_plane(
    camera: &Camera,
    pixel: [f64; 2],
    fixed: f64,
    plane: [f64; 4],
) -> Option<Vec3> {
    let ndc_x = 2.0 * pixel[0] / f64::from(camera.pixel_width()) - 1.0;
    let ndc_y = 1.0 - 2.0 * pixel[1] / f64::from(camera.pixel_height());
    let origin = camera.project([0.0; 3], fixed).clip;
    let columns: [[f64; 4]; 3] = std::array::from_fn(|axis| {
        let mut basis = [0.0; 3];
        basis[axis] = 1.0;
        let projected = camera.project(basis, fixed).clip;
        std::array::from_fn(|component| projected[component] - origin[component])
    });
    solve_three_by_three([
        [
            columns[0][0] - ndc_x * columns[0][3],
            columns[1][0] - ndc_x * columns[1][3],
            columns[2][0] - ndc_x * columns[2][3],
            -(origin[0] - ndc_x * origin[3]),
        ],
        [
            columns[0][1] - ndc_y * columns[0][3],
            columns[1][1] - ndc_y * columns[1][3],
            columns[2][1] - ndc_y * columns[2][3],
            -(origin[1] - ndc_y * origin[3]),
        ],
        [plane[0], plane[1], plane[2], -plane[3]],
    ])
}

fn rgba_from_array(value: [f32; 4]) -> LinearRgba {
    LinearRgba {
        r: f64::from(value[0]),
        g: f64::from(value[1]),
        b: f64::from(value[2]),
        a: f64::from(value[3]),
    }
}

fn shade_vector(
    camera: &Camera,
    vector: &CompiledVector,
    pixel: [u32; 2],
    samples: u32,
    sample: [u32; 2],
) -> Option<VectorSample> {
    let point = [
        f64::from(pixel[0]) + (f64::from(sample[0]) + 0.5) / f64::from(samples),
        f64::from(pixel[1]) + (f64::from(sample[1]) + 0.5) / f64::from(samples),
    ];
    let fill_coverage = if vector.draws_fill {
        fill::coverage_at_subcell(
            &vector.fill,
            [0.0; 2],
            pixel[1],
            pixel[0],
            samples,
            sample[0],
            sample[1],
        )
    } else {
        0.0
    };
    let stroke = vector_stroke_sample(camera, vector, point);
    let mut fill_source = None;
    let mut fill_depth = None;
    if fill_coverage > 0.0 {
        let fill_world = vector.fill_plane.and_then(|plane| {
            world_on_vector_plane(camera, point, vector.style.is_fixed_in_frame, plane)
        });
        let parameter = vector
            .field
            .as_ref()
            .zip(fill_world)
            .map_or(0.0, |(field, world)| field.param_at(world));
        let rgba = vector
            .style
            .fill_profile
            .as_ref()
            .zip(vector.field.as_ref())
            .zip(fill_world)
            .map_or_else(
                || fill::fill_rgba_at(&vector.style, parameter),
                |((profile, field), world)| field.rgba_at(profile, world),
            );
        let mut color = rgba_from_array(rgba);
        if !fill::fill_is_flat(&vector.style)
            && vector.style.fill_border_width > 0.0
            && let Some(nearest) = vector_nearest(camera, vector, point)
        {
            let curve = &vector.curves[nearest.curve];
            // `border_width_px` is the whole inward band, whereas the stroke
            // construction helper accepts a full centred-stroke width and
            // returns its half-width. Doubling here preserves the same unit
            // conversion without growing the fill silhouette.
            let width = projected_width_toward(
                camera,
                &vector.style,
                vector.normal,
                CurvePosition {
                    world: curve.world,
                    t: nearest.t,
                    s: nearest.s,
                },
                point,
                Some(2.0 * f64::from(vector.style.fill_border_width)),
            );
            let border = fill::border_coverage(
                nearest.distance,
                width,
                f64::from(vector.style.anti_alias_width),
            );
            if border > 0.0 {
                let edge = rgba_from_array(fill::fill_rgba_at(
                    &vector.style,
                    vector
                        .style
                        .fill_endpoint_parameter(nearest.s, nearest.t == 1.0),
                ));
                color = mix_color(color, edge, border);
            }
        }
        if let Some(plane) = vector.fill_plane
            && let Some(world) = fill_world
        {
            if vector.style.shading != [0.0; 3] {
                color = finalize_color(
                    color,
                    world,
                    [plane[0], plane[1], plane[2]],
                    vector.style.shading,
                    camera.light_source_position(),
                    camera.location(),
                );
            }
            fill_depth = camera
                .project(world, vector.style.is_fixed_in_frame)
                .pixel(camera.pixel_shape())
                .map(|projected| projected[2]);
        }
        color.a *= fill_coverage;
        fill_source = Some(VectorFragment {
            source: color,
            depth: fill_depth.unwrap_or(1.0) as f32,
        });
    }
    let stroke_source = stroke.and_then(|(coverage, s, world, depth)| {
        if coverage <= 0.0 {
            return None;
        }
        let mut color = rgba_from_array(stroke_rgba_at(&vector.style, s));
        if vector.style.shading != [0.0; 3] {
            color = finalize_color(
                color,
                world,
                vector.normal,
                vector.style.shading,
                camera.light_source_position(),
                camera.location(),
            );
        }
        color.a *= coverage;
        Some(VectorFragment {
            source: color,
            depth: depth as f32,
        })
    });
    if fill_source.is_none() && stroke_source.is_none() {
        return None;
    }
    Some(VectorSample {
        fill: fill_source,
        stroke: stroke_source,
        stroke_behind: vector.style.stroke_behind,
    })
}

#[cfg(test)]
fn source_over_premul(source: PremulRgba, destination: PremulRgba) -> PremulRgba {
    let remaining = 1.0 - source.a;
    PremulRgba {
        r: source.r + destination.r * remaining,
        g: source.g + destination.g * remaining,
        b: source.b + destination.b * remaining,
        a: source.a + destination.a * remaining,
    }
}

struct TileScratchPoolState {
    idle: Vec<CameraScratch>,
    slots: usize,
}

struct TileScratchPool {
    identity: EngineIdentity,
    state: Mutex<TileScratchPoolState>,
    available: Condvar,
    heap_allocs: AtomicU64,
}

impl std::fmt::Debug for TileScratchPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TileScratchPool")
            .field("slots", &self.slots())
            .field("heap_allocs", &self.heap_allocs())
            .finish()
    }
}

impl TileScratchPool {
    fn new() -> Self {
        Self::with_identity(EngineIdentity::certified())
    }

    fn with_identity(identity: EngineIdentity) -> Self {
        Self {
            identity,
            state: Mutex::new(TileScratchPoolState {
                idle: Vec::new(),
                slots: 0,
            }),
            available: Condvar::new(),
            heap_allocs: AtomicU64::new(0),
        }
    }

    fn begin_frame(&self) {
        self.heap_allocs.store(0, Ordering::Relaxed);
    }

    fn heap_allocs(&self) -> u64 {
        self.heap_allocs.load(Ordering::Relaxed)
    }

    fn slots(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .slots
    }

    fn prepare(
        &self,
        max_pixels: usize,
        sample_grid: u32,
        workers: usize,
    ) -> Result<(), FrameError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let additional = workers.saturating_sub(state.slots);
        if additional == 0 {
            return Ok(());
        }
        let required_capacity = state
            .slots
            .checked_add(additional)
            .ok_or(FrameError::TooLarge)?;
        if state.idle.capacity() < required_capacity {
            let reserve = required_capacity
                .checked_sub(state.idle.len())
                .ok_or(FrameError::TooLarge)?;
            state
                .idle
                .try_reserve_exact(reserve)
                .map_err(|_| FrameError::TooLarge)?;
            self.heap_allocs.fetch_add(1, Ordering::Relaxed);
        }
        for _ in 0..additional {
            let scratch = CameraScratch::new(max_pixels, sample_grid, self.identity)?;
            state.idle.push(scratch);
            state.slots += 1;
            self.heap_allocs
                .fetch_add(CameraScratch::HEAP_ALLOCATIONS, Ordering::Relaxed);
        }
        Ok(())
    }

    fn checkout(&self) -> PooledTileScratch<'_> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(scratch) = state.idle.pop() {
                return PooledTileScratch {
                    pool: self,
                    scratch: Some(scratch),
                };
            }
            state = self
                .available
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

struct PooledTileScratch<'a> {
    pool: &'a TileScratchPool,
    scratch: Option<CameraScratch>,
}

impl std::ops::Deref for PooledTileScratch<'_> {
    type Target = CameraScratch;

    fn deref(&self) -> &Self::Target {
        self.scratch
            .as_ref()
            .expect("checked-out 3D scratch is populated")
    }
}

impl std::ops::DerefMut for PooledTileScratch<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.scratch
            .as_mut()
            .expect("checked-out 3D scratch is populated")
    }
}

impl Drop for PooledTileScratch<'_> {
    fn drop(&mut self) {
        if let Some(scratch) = self.scratch.take() {
            let mut state = self
                .pool
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            debug_assert!(state.idle.len() < state.slots);
            debug_assert!(state.idle.capacity() >= state.slots);
            state.idle.push(scratch);
            drop(state);
            self.pool.available.notify_one();
        }
    }
}

/// Only the selected arithmetic allocates color storage. Depth, sample
/// classification and geometric coverage are unchanged for every CPU policy.
enum CameraScratch {
    Certified(TileScratch<CertifiedScalar>),
    CertifiedTier(TileScratch<CertifiedBuildTier>),
    Fast(TileScratch<FastScalar>),
    FastTier(TileScratch<FastBuildTier>),
}

impl CameraScratch {
    const HEAP_ALLOCATIONS: u64 = 3;

    fn new(
        max_pixels: usize,
        sample_grid: u32,
        identity: EngineIdentity,
    ) -> Result<Self, FrameError> {
        match (identity.engine, identity.tier) {
            (EngineKind::CertifiedCpu, Tier::Scalar) => {
                TileScratch::new(max_pixels, sample_grid).map(Self::Certified)
            }
            (EngineKind::CertifiedCpu, _) => {
                TileScratch::new(max_pixels, sample_grid).map(Self::CertifiedTier)
            }
            (EngineKind::FastCpu, Tier::Scalar) => {
                TileScratch::new(max_pixels, sample_grid).map(Self::Fast)
            }
            (EngineKind::FastCpu, _) => {
                TileScratch::new(max_pixels, sample_grid).map(Self::FastTier)
            }
            (EngineKind::Metal | EngineKind::Cuda, _) => {
                unreachable!("camera CPU identity is validated before scratch admission")
            }
        }
    }
}

struct TileScratch<K: PixelKernel> {
    max_pixels: usize,
    sample_grid: u32,
    samples_per_pixel: usize,
    boundary: Vec<bool>,
    color: Vec<K::Pixel>,
    depth: Vec<f32>,
}

fn scratch_buffer<T: Clone>(len: usize, value: T) -> Result<Vec<T>, FrameError> {
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(len)
        .map_err(|_| FrameError::TooLarge)?;
    buffer.resize(len, value);
    Ok(buffer)
}

impl<K: PixelKernel> TileScratch<K> {
    fn new(max_pixels: usize, sample_grid: u32) -> Result<Self, FrameError> {
        let sample_edge = usize::try_from(sample_grid).map_err(|_| FrameError::TooLarge)?;
        let samples_per_pixel = sample_edge
            .checked_mul(sample_edge)
            .ok_or(FrameError::TooLarge)?;
        let samples = max_pixels
            .checked_mul(samples_per_pixel)
            .ok_or(FrameError::TooLarge)?;
        Ok(Self {
            max_pixels,
            sample_grid,
            samples_per_pixel,
            boundary: scratch_buffer(max_pixels, false)?,
            color: scratch_buffer(samples, K::from_premul(PremulRgba::TRANSPARENT))?,
            depth: scratch_buffer(samples, 1.0)?,
        })
    }

    fn clear(&mut self, width: usize, height: usize, background: LinearRgba) {
        let pixels = width * height;
        debug_assert!(pixels <= self.max_pixels);
        self.boundary[..pixels].fill(false);
        self.color[..pixels * self.samples_per_pixel]
            .fill(K::from_premul(background.premultiply()));
        self.depth[..pixels * self.samples_per_pixel].fill(1.0);
    }

    fn mark_triangle_boundary(
        &mut self,
        triangle: &RasterTriangle,
        rectangle: [u32; 4],
        width: usize,
        height: usize,
    ) {
        let [x0, y0, x1, y1] = rectangle;
        let lo_x = triangle.bounds[0].floor().max(f64::from(x0)) as u32;
        let lo_y = triangle.bounds[1].floor().max(f64::from(y0)) as u32;
        let hi_x = triangle.bounds[2].ceil().min(f64::from(x1)) as u32;
        let hi_y = triangle.bounds[3].ceil().min(f64::from(y1)) as u32;
        for y in lo_y..hi_y {
            for x in lo_x..hi_x {
                let corners = [
                    [f64::from(x), f64::from(y)],
                    [f64::from(x + 1), f64::from(y)],
                    [f64::from(x), f64::from(y + 1)],
                    [f64::from(x + 1), f64::from(y + 1)],
                ];
                if !corners
                    .into_iter()
                    .all(|point| barycentric(triangle, point).is_some())
                {
                    let local_x = (x - x0) as usize;
                    let local_y = (y - y0) as usize;
                    if local_x < width && local_y < height {
                        self.boundary[local_y * width + local_x] = true;
                    }
                }
            }
        }
    }

    fn mark_vector_boundaries(
        &mut self,
        camera: &Camera,
        vector: &CompiledVector,
        rectangle: [u32; 4],
        width: usize,
        height: usize,
    ) {
        let [x0, y0, x1, y1] = rectangle;
        for y in y0..y1 {
            for x in x0..x1 {
                let fill = if vector.draws_fill {
                    fill::coverage_at_cell::<f64>(&vector.fill, [0.0; 2], y, x)
                } else {
                    0.0
                };
                let fill_edge = vector.draws_fill
                    && fill::boundary_crossings_at_cell(&vector.fill, [0.0; 2], y, x) > 0;
                let center =
                    vector_stroke_sample(camera, vector, [f64::from(x) + 0.5, f64::from(y) + 0.5])
                        .map_or(0.0, |sample| sample.0);
                let mut stroke_min = center;
                let mut stroke_max = center;
                for sample_y in 0..self.sample_grid {
                    for sample_x in 0..self.sample_grid {
                        let dy = (f64::from(sample_y) + 0.5) / f64::from(self.sample_grid);
                        let dx = (f64::from(sample_x) + 0.5) / f64::from(self.sample_grid);
                        let coverage = vector_stroke_sample(
                            camera,
                            vector,
                            [f64::from(x) + dx, f64::from(y) + dy],
                        )
                        .map_or(0.0, |sample| sample.0);
                        stroke_min = stroke_min.min(coverage);
                        stroke_max = stroke_max.max(coverage);
                    }
                }
                let stroke_edge =
                    stroke_max > 0.0 && (stroke_min < 1.0 || stroke_max - stroke_min > 1e-12);
                if (fill > 0.0 && fill < 1.0) || fill_edge || stroke_edge {
                    let local_x = (x - x0) as usize;
                    let local_y = (y - y0) as usize;
                    if local_x < width && local_y < height {
                        self.boundary[local_y * width + local_x] = true;
                    }
                }
            }
        }
    }

    fn raster_triangle(
        &mut self,
        triangle: &RasterTriangle,
        shader: Shader<'_>,
        depth_test: bool,
        rectangle: [u32; 4],
        width: usize,
        height: usize,
    ) {
        let [x0, y0, x1, y1] = rectangle;
        let lo_x = triangle.bounds[0].floor().max(f64::from(x0)) as u32;
        let lo_y = triangle.bounds[1].floor().max(f64::from(y0)) as u32;
        let hi_x = triangle.bounds[2].ceil().min(f64::from(x1)) as u32;
        let hi_y = triangle.bounds[3].ceil().min(f64::from(y1)) as u32;
        for y in lo_y..hi_y {
            for x in lo_x..hi_x {
                let local_x = (x - x0) as usize;
                let local_y = (y - y0) as usize;
                if local_x >= width || local_y >= height {
                    continue;
                }
                let pixel = local_y * width + local_x;
                let samples = if self.boundary[pixel] {
                    self.sample_grid
                } else {
                    1
                };
                for sample_y in 0..samples {
                    for sample_x in 0..samples {
                        let point = [
                            f64::from(x) + (f64::from(sample_x) + 0.5) / f64::from(samples),
                            f64::from(y) + (f64::from(sample_y) + 0.5) / f64::from(samples),
                        ];
                        let Some(weights) = barycentric(triangle, point) else {
                            continue;
                        };
                        let Some((attributes, depth)) = perspective_attributes(triangle, weights)
                        else {
                            continue;
                        };
                        let sample = if samples == 1 {
                            0
                        } else {
                            (sample_y * self.sample_grid + sample_x) as usize
                        };
                        let slot = pixel * self.samples_per_pixel + sample;
                        let depth = depth as f32;
                        if depth_test && depth >= self.depth[slot] {
                            continue;
                        }
                        let Some(source) = shade(shader, attributes) else {
                            continue;
                        };
                        self.color[slot] = K::source_over_linear(source, self.color[slot]);
                        if depth_test {
                            self.depth[slot] = depth;
                        }
                    }
                }
            }
        }
    }

    fn raster_vector(
        &mut self,
        camera: &Camera,
        vector: &CompiledVector,
        depth_test: bool,
        rectangle: [u32; 4],
        width: usize,
        height: usize,
    ) {
        let [x0, y0, x1, y1] = rectangle;
        for y in y0..y1 {
            for x in x0..x1 {
                let local_x = (x - x0) as usize;
                let local_y = (y - y0) as usize;
                if local_x >= width || local_y >= height {
                    continue;
                }
                let pixel = local_y * width + local_x;
                let samples = if self.boundary[pixel] {
                    self.sample_grid
                } else {
                    1
                };
                for sample_y in 0..samples {
                    for sample_x in 0..samples {
                        let Some(vector_sample) =
                            shade_vector(camera, vector, [x, y], samples, [sample_x, sample_y])
                        else {
                            continue;
                        };
                        let sample = if samples == 1 {
                            0
                        } else {
                            (sample_y * self.sample_grid + sample_x) as usize
                        };
                        let slot = pixel * self.samples_per_pixel + sample;
                        let fragments = if vector_sample.stroke_behind {
                            [vector_sample.stroke, vector_sample.fill]
                        } else {
                            [vector_sample.fill, vector_sample.stroke]
                        };
                        if !depth_test {
                            // Preserve the certified association used before
                            // fill/stroke acquired distinct depth values:
                            // assemble this vector command over transparent,
                            // then composite the command once into the painter
                            // sequence. Source-over is associative over the
                            // reals, but changing the f64 grouping can move f16
                            // output bits for no semantic gain.
                            let mut source = K::from_premul(PremulRgba::TRANSPARENT);
                            for fragment in fragments.into_iter().flatten() {
                                source = K::source_over_linear(fragment.source, source);
                            }
                            self.color[slot] = K::source_over_premul(source, self.color[slot]);
                            continue;
                        }
                        for fragment in fragments.into_iter().flatten() {
                            if fragment.depth >= self.depth[slot] {
                                continue;
                            }
                            self.color[slot] =
                                K::source_over_linear(fragment.source, self.color[slot]);
                            self.depth[slot] = fragment.depth;
                        }
                    }
                }
            }
        }
    }

    fn resolve(&self, x: usize, y: usize, width: usize) -> K::Pixel {
        let pixel = y * width + x;
        if !self.boundary[pixel] || self.samples_per_pixel == 1 {
            return self.color[pixel * self.samples_per_pixel];
        }
        let start = pixel * self.samples_per_pixel;
        let mut sum = K::from_premul(PremulRgba::TRANSPARENT);
        for sample in &self.color[start..start + self.samples_per_pixel] {
            sum = K::add(sum, *sample);
        }
        let inverse = 1.0 / self.samples_per_pixel as f64;
        K::scale(sum, inverse)
    }
}

fn shade(shader: Shader<'_>, attributes: Attributes) -> Option<LinearRgba> {
    match shader {
        Shader::Gouraud => {
            let mut color = array_rgba(attributes.color);
            color.a *= attributes.opacity.clamp(0.0, 1.0);
            Some(color)
        }
        Shader::Texture {
            material,
            shading,
            light_position,
            camera_position,
        } => {
            let mut color = material.light.sample(attributes.uv, material.sampler);
            // The Reference interpolates already-unit vertex normals and uses
            // the resulting varying directly. Renormalizing here changes both
            // its light/dark texture transition and fragment lighting.
            let normal = attributes.normal;
            if let Some(dark) = material.dark {
                let dark_color = dark.sample(attributes.uv, material.sampler);
                let to_light = normalize(sub(light_position, attributes.world)).unwrap_or([0.0; 3]);
                let alpha = smoothstep(-DARK_SHIFT, DARK_SHIFT, dot(to_light, normal));
                color = mix_color(dark_color, color, alpha);
            }
            if material.discard_transparent && color.a == 0.0 {
                return None;
            }
            color = finalize_color(
                color,
                attributes.world,
                normal,
                shading,
                light_position,
                camera_position,
            );
            if material.discard_transparent {
                // TexturedSurface overrides sampled alpha with its vertex
                // opacity after the zero-alpha discard.
                color.a = attributes.opacity.clamp(0.0, 1.0);
            } else {
                // ImageMobject multiplies sampled alpha.
                color.a *= attributes.opacity.clamp(0.0, 1.0);
            }
            Some(color)
        }
        Shader::Dot {
            center,
            radius,
            mut color,
            glow_factor,
            shading,
            to_camera,
            scaled_aa_width,
            light_position,
            camera_position,
        } => {
            let r =
                (attributes.uv[0] * attributes.uv[0] + attributes.uv[1] * attributes.uv[1]).sqrt();
            if r > 1.0 {
                return None;
            }
            color.a *= true_dot_alpha(r, scaled_aa_width, glow_factor);
            if shading != [0.0; 3] {
                let point = add(
                    attributes.world,
                    mul(to_camera, radius * (1.0 - r * r).max(0.0).sqrt()),
                );
                let normal = normalize(sub(point, center)).unwrap_or(to_camera);
                color = finalize_color(
                    color,
                    point,
                    normal,
                    shading,
                    light_position,
                    camera_position,
                );
            }
            Some(color)
        }
    }
}

fn mix_color(a: LinearRgba, b: LinearRgba, alpha: f64) -> LinearRgba {
    let mix = |x: f64, y: f64| x + (y - x) * alpha;
    LinearRgba {
        r: mix(a.r, b.r),
        g: mix(a.g, b.g),
        b: mix(a.b, b.b),
        a: mix(a.a, b.a),
    }
}

#[cfg(test)]
fn source_over(source: LinearRgba, destination: PremulRgba) -> PremulRgba {
    let source = source.premultiply();
    let remaining = 1.0 - source.a;
    PremulRgba {
        r: source.r + destination.r * remaining,
        g: source.g + destination.g * remaining,
        b: source.b + destination.b * remaining,
        a: source.a + destination.a * remaining,
    }
}

fn write_pixel(value: PremulRgba, output: &mut [u8]) {
    let straight = if value.a > 0.0 {
        [
            value.r / value.a,
            value.g / value.a,
            value.b / value.a,
            value.a,
        ]
    } else {
        [0.0; 4]
    };
    for (component, bytes) in straight.into_iter().zip(output.as_chunks_mut::<2>().0) {
        bytes.copy_from_slice(&fmn_frame::half::f16_from_f32(component as f32).to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fmn_core::color::Srgb;
    use fmn_frame::half::f16_to_f64;
    use fmn_hash::sha256;
    use fmn_mobject::{JointType, Mobject, RecordBuffer, RecordSchema, Stage, Uniforms};

    fn color(hex: &str, alpha: f64) -> LinearRgba {
        Srgb::from_hex(hex).expect("hex").to_linear(alpha)
    }

    fn vertex(point: Vec3, normal: Vec3, color: LinearRgba) -> SurfaceVertex {
        SurfaceVertex::colored(point, normal, color)
    }

    fn full_triangle(z: f64, color: LinearRgba) -> SurfaceMesh {
        SurfaceMesh::new(
            vec![
                vertex([-20.0, -20.0, z], [0.0, 0.0, 1.0], color),
                vertex([20.0, -20.0, z], [0.0, 0.0, 1.0], color),
                vertex([0.0, 20.0, z], [0.0, 0.0, 1.0], color),
            ],
            vec![0, 1, 2],
        )
        .expect("mesh")
    }

    fn camera() -> Camera {
        Camera::new(crate::camera::CameraConfig {
            resolution: (32, 24),
            samples: 2,
            background: color("#000000", 1.0),
            ..crate::camera::CameraConfig::default()
        })
        .expect("camera")
    }

    #[test]
    fn camera_certified_kernels_preserve_original_f64_compositing_bits() {
        fn bits(value: PremulRgba) -> [u64; 4] {
            [value.r, value.g, value.b, value.a].map(f64::to_bits)
        }
        let mut original = color("#123456", 0.314_159_265_358).premultiply();
        let mut scalar = CertifiedScalar::from_premul(original);
        let mut tier = CertifiedBuildTier::from_premul(original);
        for index in 0..96 {
            // Neither color nor opacity is exactly representable in f32.
            // Narrowing the certified camera shader at the kernel boundary
            // must fail this before any f16 writeback can hide the change.
            let source = LinearRgba {
                r: (f64::from(index) + 1.0) / 113.0,
                g: (f64::from(index) + 2.0) / 127.0,
                b: (f64::from(index) + 3.0) / 139.0,
                a: (f64::from(index) + 0.1) / 157.0,
            };
            original = source_over(source, original);
            scalar = CertifiedScalar::source_over_linear(source, scalar);
            tier = CertifiedBuildTier::source_over_linear(source, tier);
            assert_eq!(bits(CertifiedScalar::to_premul(scalar)), bits(original));
            assert_eq!(bits(CertifiedBuildTier::to_premul(tier)), bits(original));

            let source = source.premultiply();
            original = source_over_premul(source, original);
            scalar = CertifiedScalar::source_over_premul(source, scalar);
            tier = CertifiedBuildTier::source_over_premul(
                CertifiedBuildTier::from_premul(source),
                tier,
            );
            assert_eq!(bits(CertifiedScalar::to_premul(scalar)), bits(original));
            assert_eq!(bits(CertifiedBuildTier::to_premul(tier)), bits(original));
        }
    }

    #[test]
    fn camera_fast_hdr_tiny_alpha_preserves_finite_visible_contributions() {
        let camera = camera();
        // These are admitted finite shader inputs. Their premultiplied RGB
        // remains ordinary visible light, while casting the straight RGB and
        // opacity independently to f32 would produce infinity times zero.
        let paint = LinearRgba {
            r: 1e100,
            g: 5e99,
            b: 2.5e99,
            a: 1e-100,
        };
        let mesh = full_triangle(0.0, paint);
        let surface = ThreeDDraw::Surface(SurfaceDraw {
            shading: [0.0; 3],
            ..SurfaceDraw::new(&mesh)
        });
        let dot = ThreeDDraw::TrueDot(TrueDotDraw::new([0.0; 3], 1.3, paint));
        for draw in [surface, dot] {
            let draws = [draw];
            let prepare = |engine, tier| {
                ThreeDJob::new(&camera, &draws, Tiling::default())
                    .unwrap()
                    .with_identity(EngineIdentity {
                        engine,
                        tier,
                        renderer_version: RENDERER_VERSION,
                    })
                    .unwrap()
            };
            let reference = prepare(EngineKind::CertifiedCpu, Tier::Scalar)
                .render(1)
                .unwrap();
            assert!(pixel(&reference, 16, 12)[0] > 0.5);
            for &tier in Tier::ALL {
                let fast = prepare(EngineKind::FastCpu, tier);
                let serial = fast.render(1).unwrap();
                assert!(pixel(&serial, 16, 12)[0] > 0.5);
                for y in 0..camera.pixel_height() {
                    for x in 0..camera.pixel_width() {
                        for (expected, actual) in pixel(&reference, x, y)
                            .into_iter()
                            .zip(pixel(&serial, x, y))
                        {
                            assert!(expected.is_finite() && actual.is_finite());
                            assert!((expected - actual).abs() <= 2e-3);
                        }
                    }
                }
                for threads in [4, 16] {
                    assert_eq!(fast.render(threads).unwrap().as_bytes(), serial.as_bytes());
                }
            }
        }
    }

    #[test]
    fn camera_cpu_identity_is_validated_and_frozen_with_projection() {
        let camera = camera();
        let draws = [ThreeDDraw::TrueDot(TrueDotDraw::new(
            [0.0; 3],
            0.8,
            color("#acf357", 0.73),
        ))];
        let prepare = || ThreeDJob::new(&camera, &draws, Tiling::default()).unwrap();
        let original = prepare();
        assert_eq!(original.engine_identity(), EngineIdentity::certified());
        original.render(4).unwrap();
        let original_pool = Arc::clone(&original.scratch_pool);
        let fast = original.with_identity(EngineIdentity::fast()).unwrap();
        assert_eq!(fast.engine_identity(), EngineIdentity::fast());
        assert!(!Arc::ptr_eq(&original_pool, &fast.scratch_pool));
        assert_eq!(original_pool.slots(), 4);
        assert_eq!(fast.scratch_pool.slots(), 0);
        let expected = fast.render(4).unwrap();
        let projection = fast.into_projection().unwrap();
        assert_eq!(projection.engine_identity(), EngineIdentity::fast());
        for threads in [1, 4] {
            let replay = projection.bind(&camera, &draws).unwrap();
            assert_eq!(replay.engine_identity(), EngineIdentity::fast());
            assert!(Arc::ptr_eq(&projection.scratch_pool, &replay.scratch_pool));
            assert_eq!(
                replay.render(threads).unwrap().as_bytes(),
                expected.as_bytes()
            );
            assert_eq!(projection.scratch_pool.heap_allocs(), 0);
        }

        for engine in [EngineKind::Metal, EngineKind::Cuda] {
            let identity = EngineIdentity {
                engine,
                ..EngineIdentity::certified()
            };
            assert_eq!(
                prepare().with_identity(identity).unwrap_err(),
                ThreeDError::Engine(FrameJobError::UnsupportedEngine { engine })
            );
        }
        let version = EngineIdentity {
            renderer_version: RENDERER_VERSION + 1,
            ..EngineIdentity::fast()
        };
        assert_eq!(
            prepare().with_identity(version).unwrap_err(),
            ThreeDError::Engine(FrameJobError::RendererVersionMismatch {
                requested: RENDERER_VERSION + 1,
                compiled: RENDERER_VERSION,
            })
        );
    }

    #[test]
    fn camera_fast_scratch_halves_color_storage_and_reuses_the_pool() {
        fn storage<K: PixelKernel>(scratch: &TileScratch<K>) -> [usize; 3] {
            [
                scratch.color.capacity() * std::mem::size_of::<K::Pixel>(),
                scratch.depth.capacity() * std::mem::size_of::<f32>(),
                scratch.boundary.capacity() * std::mem::size_of::<bool>(),
            ]
        }
        fn pool_storage(pool: &TileScratchPool) -> [usize; 3] {
            let state = pool.state.lock().unwrap();
            assert_eq!(state.idle.len(), state.slots);
            state.idle.iter().fold([0; 3], |total, scratch| {
                let bytes = match scratch {
                    CameraScratch::Certified(scratch) => storage(scratch),
                    CameraScratch::CertifiedTier(scratch) => storage(scratch),
                    CameraScratch::Fast(scratch) => storage(scratch),
                    CameraScratch::FastTier(scratch) => storage(scratch),
                };
                std::array::from_fn(|index| total[index] + bytes[index])
            })
        }
        for samples in [1, 2, 4] {
            let camera = Camera::new(crate::CameraConfig {
                resolution: (32, 24),
                samples,
                background: color("#172849", 0.37),
                ..crate::CameraConfig::default()
            })
            .unwrap();
            let draws = [ThreeDDraw::TrueDot(TrueDotDraw::glow(
                [0.2, 0.1, 0.0],
                1.3,
                color("#acf357", 0.73),
            ))];
            for &tier in Tier::ALL {
                let prepare = |engine| {
                    ThreeDJob::new(&camera, &draws, Tiling::default())
                        .unwrap()
                        .with_identity(EngineIdentity {
                            engine,
                            tier,
                            renderer_version: RENDERER_VERSION,
                        })
                        .unwrap()
                };
                let certified = prepare(EngineKind::CertifiedCpu);
                let fast = prepare(EngineKind::FastCpu);
                let reference = certified.render(4).unwrap();
                let candidate = fast.render(4).unwrap();
                let certified_bytes = pool_storage(&certified.scratch_pool);
                let fast_bytes = pool_storage(&fast.scratch_pool);
                assert!(fast_bytes[0] > 0);
                assert_eq!(certified_bytes[0], fast_bytes[0] * 2);
                assert_eq!(certified_bytes[1..], fast_bytes[1..]);
                let mut squared = 0.0;
                let mut maximum = 0.0_f64;
                for y in 0..camera.pixel_height() {
                    for x in 0..camera.pixel_width() {
                        for (a, b) in pixel(&reference, x, y)
                            .into_iter()
                            .zip(pixel(&candidate, x, y))
                        {
                            let error = (a - b).abs();
                            maximum = maximum.max(error);
                            squared += error * error;
                        }
                    }
                }
                let channels = f64::from(camera.pixel_width() * camera.pixel_height() * 4);
                let rms = (squared / channels).sqrt();
                assert!(maximum <= crate::FAST_VISUAL_BUDGET_V1_MAX_CHANNEL_ERROR);
                assert!(rms <= crate::FAST_VISUAL_BUDGET_V1_RMS_CHANNEL_ERROR);
                eprintln!(
                    "camera CPU same-run samples={samples} tier={tier:?}: max={maximum} rms={rms} certified_color_bytes={} fast_color_bytes={} depth_bytes={} boundary_bytes={}",
                    certified_bytes[0], fast_bytes[0], fast_bytes[1], fast_bytes[2],
                );
                assert_eq!(fast.render(1).unwrap().as_bytes(), candidate.as_bytes());
                assert_eq!(fast.scratch_pool.heap_allocs(), 0);
                assert_eq!(pool_storage(&fast.scratch_pool), fast_bytes);
            }
        }
    }

    #[test]
    fn camera_sorted_faces_match_explicit_painter_order_from_both_sides() {
        let mut vertices = Vec::new();
        for (z, tint) in [(0.5, "#ff0000"), (-0.5, "#0000ff")] {
            vertices.extend(full_triangle(z, color(tint, 0.5)).vertices);
        }
        let authored = SurfaceMesh::new(vertices.clone(), vec![0, 1, 2, 3, 4, 5]).unwrap();
        let sorted = authored.clone().always_sort_to_camera();
        let render = |camera: &Camera, mesh: &SurfaceMesh, threads| {
            let draws = [ThreeDDraw::Surface(SurfaceDraw {
                shading: [0.0; 3],
                depth_test: false,
                ..SurfaceDraw::new(mesh)
            })];
            ThreeDJob::new(camera, &draws, Tiling::default())
                .unwrap()
                .render(threads)
                .unwrap()
                .as_bytes()
                .to_vec()
        };
        for (phi, indices) in [
            (0.0, vec![3, 4, 5, 0, 1, 2]),
            (std::f64::consts::PI, vec![0, 1, 2, 3, 4, 5]),
        ] {
            let mut camera = camera();
            camera
                .frame_mut()
                .set_euler_angles(None, Some(phi), None)
                .unwrap();
            let oracle = SurfaceMesh::new(vertices.clone(), indices).unwrap();
            let expected = render(&camera, &oracle, 1);
            for threads in [1, 4, 16] {
                assert_eq!(render(&camera, &sorted, threads), expected);
            }
            if phi == 0.0 {
                assert_ne!(
                    render(&camera, &authored, 1),
                    expected,
                    "the control must expose reversed translucent compositing"
                );
            }
        }
        assert_eq!(
            sorted.indices(),
            authored.indices(),
            "sorting never rewrites the mesh"
        );
    }

    #[test]
    fn camera_face_order_has_stable_ties_and_admits_its_scratch_before_allocating() {
        let mut mesh = SurfaceMesh::new(
            full_triangle(0.0, color("#ffffff", 0.5)).vertices,
            vec![0, 1, 2, 2, 0, 1, 1, 2, 0],
        )
        .unwrap()
        .always_sort_to_camera();
        let bytes = 3 * std::mem::size_of::<(f64, usize)>() as u64;
        let mut exact = PreparationBudget::new(ThreeDPreparationLimits {
            max_working_bytes: bytes,
            ..ThreeDPreparationLimits::default()
        });
        let order = surface_face_order(&mesh, [0.0, 0.0, 10.0], &mut exact).unwrap();
        assert_eq!(order.iter().map(|row| row.1).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(exact.working_bytes, bytes);
        let mut below = PreparationBudget::new(ThreeDPreparationLimits {
            max_working_bytes: bytes - 1,
            ..ThreeDPreparationLimits::default()
        });
        assert!(matches!(
            surface_face_order(&mesh, [0.0, 0.0, 10.0], &mut below),
            Err(ThreeDError::PreparationLimitExceeded { .. })
        ));
        mesh.camera_sort_faces = false;
        let mut no_sort = PreparationBudget::new(ThreeDPreparationLimits {
            max_working_bytes: 0,
            ..ThreeDPreparationLimits::default()
        });
        assert!(
            surface_face_order(&mesh, [0.0, 0.0, 10.0], &mut no_sort)
                .unwrap()
                .is_empty()
        );
        assert_eq!(no_sort.working_bytes, 0);
    }

    #[test]
    fn camera_face_order_includes_valid_unreferenced_vertices_in_its_center() {
        let points = [
            [0.0, 0.0, 0.0],
            [0.0, -1.0, 0.0],
            [0.25, 1.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.75, -1.0, 0.0],
            [1.0, 1.0, 0.0],
        ];
        let mut vertices: Vec<_> = points
            .into_iter()
            .map(|point| vertex(point, [0.0, 0.0, 1.0], color("#ffffff", 0.5)))
            .collect();
        let without_isolated = SurfaceMesh::new(vertices.clone(), vec![0, 1, 2, 3, 4, 5])
            .unwrap()
            .always_sort_to_camera();
        vertices.push(vertex(
            [-9.0, 0.0, 0.0],
            [0.0, 0.0, 1.0],
            color("#ffffff", 0.5),
        ));
        let with_isolated = SurfaceMesh::new(vertices, vec![0, 1, 2, 3, 4, 5])
            .unwrap()
            .always_sort_to_camera();
        let order = |mesh: &SurfaceMesh| {
            surface_face_order(
                mesh,
                [0.0, 0.0, 10.0],
                &mut PreparationBudget::new(ThreeDPreparationLimits::default()),
            )
            .unwrap()
            .into_iter()
            .map(|(_, ordinal)| ordinal)
            .collect::<Vec<_>>()
        };
        assert_eq!(order(&without_isolated), [1, 0]);
        assert_eq!(order(&with_isolated), [0, 1]);
    }

    fn pixel(frame: &FrameBuffer, x: u32, y: u32) -> [f64; 4] {
        let stride = frame.layout().stride(0);
        let offset = y as usize * stride + x as usize * 8;
        let bytes = &frame.plane(0)[offset..offset + 8];
        std::array::from_fn(|index| {
            f16_to_f64(u16::from_le_bytes([bytes[index * 2], bytes[index * 2 + 1]]))
        })
    }

    fn bounds_only_draw(bounds: Option<[f64; 4]>) -> ProjectedDraw<()> {
        ProjectedDraw {
            primitive: ProjectedPrimitive::Triangles {
                triangles: Vec::new().into(),
                shader: ProjectedShader::Gouraud,
            },
            depth_test: false,
            bounds,
        }
    }

    #[test]
    fn tile_draw_bins_match_closed_bounds_at_edges_and_offscreen() {
        let bounds = [
            None,
            Some([-100.0, -100.0, -1.0, -1.0]),
            Some([100.0, 100.0, 110.0, 110.0]),
            Some([0.0, 0.0, 0.0, 0.0]),
            Some([-0.0, -0.0, 1.0, 1.0]),
            Some([8.0, 8.0, 8.0, 8.0]),
            Some([8.0 - f64::EPSILON * 8.0, 0.0, 8.0, 16.0]),
            Some([8.0, 8.0, 8.0 + f64::EPSILON * 8.0, 16.0]),
            Some([0.0, 0.0, 19.0, 13.0]),
            Some([19.0, 13.0, 19.0, 13.0]),
            Some([19.0, 0.0, 20.0, 13.0]),
            Some([-f64::MAX, -f64::MAX, 0.0, 0.0]),
        ];
        let draws: Vec<_> = bounds
            .into_iter()
            .cycle()
            .take(DRAW_BIN_MIN_DRAWS * 2)
            .map(bounds_only_draw)
            .collect();
        for (viewport, tile) in [((19, 13), 8), ((19, 13), 1), ((1, 1), u32::MAX)] {
            let mut budget = PreparationBudget::new(ThreeDPreparationLimits::default());
            let bins = build_tile_draw_bins(&draws, viewport, tile, &mut budget)
                .expect("sparse finite bounds have an index");
            let mut total = 0u64;
            for row in 0..viewport.1.div_ceil(tile) {
                for column in 0..viewport.0.div_ceil(tile) {
                    let x0 = column * tile;
                    let y0 = row * tile;
                    let rectangle = [
                        x0,
                        y0,
                        x0.saturating_add(tile).min(viewport.0),
                        y0.saturating_add(tile).min(viewport.1),
                    ];
                    let expected: Vec<_> = draws
                        .iter()
                        .enumerate()
                        .filter(|(_, draw)| bounds_intersect(draw.bounds, rectangle))
                        .map(|(index, _)| index as u32)
                        .collect();
                    assert_eq!(bins.indices(column, row), expected, "{rectangle:?}");
                    total += expected.len() as u64;
                }
            }
            assert_eq!(bins.entries.len() as u64, total);
        }

        let empty: Vec<_> = (0..DRAW_BIN_MIN_DRAWS)
            .map(|_| bounds_only_draw(None))
            .collect();
        let mut budget = PreparationBudget::new(ThreeDPreparationLimits::default());
        let bins = build_tile_draw_bins(&empty, (19, 13), 8, &mut budget)
            .expect("clipped-empty commands skip every tile");
        assert!(bins.entries.is_empty());
        assert_eq!(bins.starts, [0; 7]);
        assert!(build_tile_draw_bins::<()>(&[], (19, 13), 8, &mut budget).is_none());
    }

    #[test]
    fn optional_tile_draw_bins_obey_budget_and_leave_owned_capture_headroom() {
        let draws: Vec<_> = (0..DRAW_BIN_MIN_DRAWS)
            .map(|_| bounds_only_draw(Some([1.0, 1.0, 2.0, 2.0])))
            .collect();
        let limits = ThreeDPreparationLimits::default();
        let mut budget = PreparationBudget::new(limits);
        budget.working_bytes = 123;
        let bins = build_tile_draw_bins(&draws, (64, 64), 8, &mut budget).unwrap();
        let admitted_bytes = budget.working_bytes;
        let ownership_bytes = draws.len() as u64
            * (std::mem::size_of::<ProjectedDraw<()>>() as u64
                + std::mem::size_of::<(Vec<RasterTriangle>, [usize; 2])>() as u64);
        assert_eq!(bins.entries.len(), draws.len());

        for shortfall in [0, 1] {
            let mut budget = PreparationBudget::new(ThreeDPreparationLimits {
                max_working_bytes: admitted_bytes + ownership_bytes - shortfall,
                ..limits
            });
            budget.working_bytes = 123;
            let bins = build_tile_draw_bins(&draws, (64, 64), 8, &mut budget);
            assert_eq!(bins.is_some(), shortfall == 0);
            assert_eq!(
                budget.working_bytes,
                if shortfall == 0 { admitted_bytes } else { 123 },
                "an optional refusal must not consume budget"
            );
        }

        let mut budget = PreparationBudget::new(limits);
        assert!(build_tile_draw_bins(&draws, (u32::MAX, u32::MAX), 1, &mut budget).is_none());
        assert!(build_tile_draw_bins(&draws, (0, 64), 8, &mut budget).is_none());
        for bounds in [
            [0.0, 0.0, 64.0, 64.0], // No scan reduction for a dense list.
            [0.0, 0.0, f64::INFINITY, 64.0],
            [f64::NAN, 0.0, 1.0, 1.0],
            [2.0, 0.0, 1.0, 1.0],
        ] {
            let draws: Vec<_> = (0..DRAW_BIN_MIN_DRAWS)
                .map(|_| bounds_only_draw(Some(bounds)))
                .collect();
            assert!(build_tile_draw_bins(&draws, (64, 64), 8, &mut budget).is_none());
            assert_eq!(budget.working_bytes, 0);
        }
        let many_memberships: Vec<_> = (0..DRAW_BIN_MIN_DRAWS)
            .map(|_| bounds_only_draw(Some([0.0, 0.0, 1023.0, 1023.0])))
            .collect();
        assert!(build_tile_draw_bins(&many_memberships, (1024, 1024), 1, &mut budget).is_none());
        assert_eq!(budget.working_bytes, 0);
    }

    #[test]
    fn tile_bins_require_half_scan_reduction_with_exact_budget_headroom() {
        // Exercise the command wrapper's full grid and the common builder's
        // translated local grid. Odd baselines must round toward refusal:
        // 49 of 99 visits is useful; 50 of 99 is less than a twofold reduction.
        for (count, columns, memberships) in [
            (32usize, 2u32, 31usize),
            (32, 2, 32),
            (32, 2, 33),
            (33, 3, 49),
            (33, 3, 50),
        ] {
            for origin in [[0, 0], [2, 3]] {
                let local = origin != [0, 0];
                let viewport = if local { (48, 40) } else { (columns * 8, 8) };
                let x = f64::from(origin[0] * 8 + 1);
                let y = f64::from(origin[1] * 8 + 1);
                let draws: Vec<_> = (0..count)
                    .map(|index| {
                        let bounds = (index < memberships.min(count)).then_some([
                            x,
                            y,
                            x + if index < memberships.saturating_sub(count) {
                                8.0
                            } else {
                                1.0
                            },
                            y + 1.0,
                        ]);
                        bounds_only_draw(bounds)
                    })
                    .collect();
                let ownership_bytes = projection_owner_bytes(&draws).unwrap();
                let index_bytes = (u64::from(columns) + 1 + memberships as u64) * 4
                    + std::mem::size_of::<(TileBoundsBins, [usize; 2])>() as u64;
                let sparse_enough = memberships as u64 <= u64::from(columns) * count as u64 / 2;
                for shortfall in [0, 1] {
                    let mut budget = PreparationBudget::new(ThreeDPreparationLimits {
                        max_working_bytes: 123 + index_bytes + ownership_bytes - shortfall,
                        ..ThreeDPreparationLimits::default()
                    });
                    budget.working_bytes = 123;
                    let bins = if local {
                        build_tile_bounds_bins(
                            draws.iter().map(|draw| draw.bounds),
                            viewport,
                            8,
                            [origin[0], origin[1], origin[0] + columns - 1, origin[1]],
                            ownership_bytes,
                            &mut budget,
                        )
                    } else {
                        build_tile_draw_bins(&draws, viewport, 8, &mut budget)
                    };
                    let admitted = sparse_enough && shortfall == 0;
                    assert_eq!(bins.is_some(), admitted, "{count}/{columns}/{memberships}");
                    assert_eq!(
                        budget.working_bytes,
                        123 + if admitted { index_bytes } else { 0 },
                        "density and byte-budget refusals leave the caller unchanged"
                    );
                    if let Some(bins) = bins {
                        assert_eq!(bins.origin, origin);
                        assert_eq!(bins.entries.len(), memberships);
                        for row in 0..viewport.1.div_ceil(8) {
                            for column in 0..viewport.0.div_ceil(8) {
                                let rectangle = [column * 8, row * 8, column * 8 + 8, row * 8 + 8];
                                let expected: Vec<_> = draws
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, draw)| bounds_intersect(draw.bounds, rectangle))
                                    .map(|(index, _)| index as u32)
                                    .collect();
                                assert_eq!(bins.indices(column, row), expected);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn triangle_density_refusal_preserves_later_indexes_and_exact_budget() {
        let attributes = Attributes {
            world: [0.0; 3],
            normal: [0.0, 0.0, 1.0],
            color: [1.0; 4],
            uv: [0.0; 2],
            opacity: 0.5,
        };
        let vertex = |screen| RasterVertex {
            attributes,
            screen,
            inverse_w: 1.0,
            ndc_z: 0.0,
        };
        let make_draw = |crosses_tile: bool| {
            let triangles: Vec<_> = (0..TRIANGLE_BIN_MIN_TRIANGLES)
                .map(|index| {
                    let x = if index % 2 == 0 { 17.0 } else { 25.0 };
                    let right = if crosses_tile && index == 0 {
                        25.0
                    } else {
                        x + 1.0
                    };
                    RasterTriangle {
                        vertices: [vertex([x, 25.0]), vertex([right, 25.0]), vertex([x, 26.0])],
                        bounds: [x, 25.0, right, 26.0],
                    }
                })
                .collect();
            ProjectedDraw::<()> {
                primitive: ProjectedPrimitive::Triangles {
                    triangles: triangles.into(),
                    shader: ProjectedShader::Gouraud,
                },
                depth_test: false,
                bounds: Some([17.0, 25.0, 26.0, 26.0]),
            }
        };
        // Both draws occupy the same two-tile local grid. The first needs 33
        // candidate visits and is refused; the second needs exactly 32 of 64.
        let draws = [make_draw(true), make_draw(false)];
        let mut unchanged = PreparationBudget::new(ThreeDPreparationLimits::default());
        unchanged.working_bytes = 123;
        assert!(build_triangle_tile_bins(&draws[..1], (48, 40), 8, &mut unchanged).is_none());
        assert_eq!(unchanged.working_bytes, 123);

        let ownership_bytes = projection_owner_bytes(&draws).unwrap();
        let index_bytes = (3 + TRIANGLE_BIN_MIN_TRIANGLES as u64) * 4
            + std::mem::size_of::<(TileBoundsBins, [usize; 2])>() as u64;
        // The sparse table reserves a row for each eligible draw, even when
        // density admission later refuses one. Keep that reservation charged.
        let table_bytes = 2 * std::mem::size_of::<DrawTriangleBins>() as u64
            + std::mem::size_of::<(TriangleTileBins, [usize; 2])>() as u64;
        for shortfall in [0, 1] {
            let mut budget = PreparationBudget::new(ThreeDPreparationLimits {
                max_working_bytes: 123 + table_bytes + index_bytes + ownership_bytes - shortfall,
                ..ThreeDPreparationLimits::default()
            });
            budget.working_bytes = 123;
            let bins = build_triangle_tile_bins(&draws, (48, 40), 8, &mut budget);
            assert_eq!(bins.is_some(), shortfall == 0);
            assert_eq!(
                budget.working_bytes,
                123 + if shortfall == 0 {
                    table_bytes + index_bytes
                } else {
                    0
                }
            );
            if let Some(bins) = bins {
                assert_eq!(bins.draws.len(), 1);
                assert!(bins.for_draw(0).is_none());
                let admitted = bins.for_draw(1).unwrap();
                assert_eq!(admitted.origin, [2, 3]);
                assert_eq!(admitted.entries.len(), TRIANGLE_BIN_MIN_TRIANGLES);
                assert_eq!(
                    admitted.indices(2, 3),
                    (0..32).step_by(2).collect::<Vec<_>>()
                );
                assert_eq!(
                    admitted.indices(3, 3),
                    (1..32).step_by(2).collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn tile_draw_bins_preserve_mixed_camera_pixels_and_owned_material_indices() {
        let texture = Texture::from_rgba8(
            2,
            2,
            &[
                255, 0, 0, 160, 0, 255, 0, 0, 0, 0, 255, 220, 255, 255, 0, 90,
            ],
            crate::texture::TextureEncoding::Linear,
        )
        .unwrap();
        let dark = Texture::from_rgba8(
            1,
            1,
            &[20, 60, 130, 210],
            crate::texture::TextureEncoding::Linear,
        )
        .unwrap();
        let mesh = SurfaceMesh::new(
            vec![
                SurfaceVertex::textured([-2.5, -1.5, -0.2], [0.0, 0.0, 1.0], [0.0, 1.0], 0.8),
                SurfaceVertex::textured([2.5, -1.5, 0.3], [0.0, 0.0, 1.0], [1.0, 1.0], 0.8),
                SurfaceVertex::textured([2.5, 1.5, 0.3], [0.0, 0.0, 1.0], [1.0, 0.0], 0.8),
                SurfaceVertex::textured([-2.5, 1.5, -0.2], [0.0, 0.0, 1.0], [0.0, 0.0], 0.8),
            ],
            vec![0, 1, 2, 0, 2, 3],
        )
        .unwrap();
        let background_mesh = full_triangle(-2.0, color("#604080", 0.3));

        for (samples, fine_tile) in [(1, 8), (2, 11), (4, 8)] {
            let camera = Camera::new(crate::camera::CameraConfig {
                resolution: (63, 47),
                samples,
                background: color("#102030", 0.4),
                ..crate::camera::CameraConfig::default()
            })
            .unwrap();
            let plan = vector_plan(
                &path_points(
                    &[[-3.0, -1.5, 0.5], [0.0, 2.5, 0.5], [3.0, -1.5, 0.5]],
                    true,
                ),
                [0.2, 0.7, 0.3, 0.5],
                [0.9, 0.7, 0.1, 0.8],
                1.6,
                camera.revision(),
                |uniforms| {
                    uniforms.depth_test = true;
                    uniforms.clip_planes[0] = [1.0, 0.0, 0.0, 1.0];
                },
            );
            let mut surface = SurfaceDraw::new(&background_mesh);
            surface.shading = [0.0; 3];
            let mut image = SurfaceDraw::image(&mesh, &texture);
            image.clip_planes[0] = [1.0, 0.0, 0.0, 0.5];
            let mut draws = vec![ThreeDDraw::Surface(surface), ThreeDDraw::Surface(image)];
            for index in 0..40 {
                let mut dot = TrueDotDraw::new(
                    [
                        (index % 8) as f64 * 1.2 - 4.2,
                        (index / 8) as f64 * 1.1 - 2.2,
                        (index % 3) as f64 * 0.6 - 0.3,
                    ],
                    0.25,
                    color(if index % 2 == 0 { "#E04070" } else { "#40C0F0" }, 0.65),
                );
                dot.depth_test = index % 2 == 0;
                dot.glow_factor = if index % 3 == 0 { GLOW_DOT_FACTOR } else { 0.0 };
                if index == 4 {
                    draws.push(ThreeDDraw::Vector(VectorDraw::new(&plan, 0)));
                }
                if index == 5 {
                    dot.clip_planes[0] = [1.0, 0.0, 0.0, -1000.0];
                } else if index == 6 {
                    dot.center = [1000.0, 1000.0, 0.0];
                } else if index == 7 {
                    dot.radius = 0.0;
                }
                draws.push(ThreeDDraw::TrueDot(dot));
            }
            let mut textured = SurfaceDraw::new(&mesh);
            textured.material =
                SurfaceMaterial::Texture(TextureMaterial::surface(&dark, Some(&texture)));
            textured.clip_planes[0] = [-1.0, 0.0, 0.0, 0.2];
            draws.push(ThreeDDraw::Surface(textured));
            let tiling = Tiling {
                macro_tile: 32,
                fine_tile,
            };
            let mut job = ThreeDJob::new(&camera, &draws, tiling).unwrap();
            let bins = Arc::clone(job.draw_bins.as_ref().expect("mixed scene is tile indexed"));
            assert!(job.disable_tile_draw_bins_for_test());
            let expected = job.render(1).unwrap();
            let index_bytes = (bins.starts.len() + bins.entries.len()) as u64
                * std::mem::size_of::<u32>() as u64
                + std::mem::size_of::<(TileBoundsBins, [usize; 2])>() as u64;
            let exact_geometry_limit = ThreeDPreparationLimits {
                max_working_bytes: job.preparation_bytes() - index_bytes,
                ..ThreeDPreparationLimits::default()
            };
            let budget_fallback =
                ThreeDJob::new_with_limits(&camera, &draws, tiling, exact_geometry_limit).unwrap();
            assert!(budget_fallback.draw_bins.is_none());
            assert_eq!(
                budget_fallback.render(4).unwrap().as_bytes(),
                expected.as_bytes()
            );
            let full_scan_count = u64::from(camera.pixel_width().div_ceil(fine_tile))
                * u64::from(camera.pixel_height().div_ceil(fine_tile))
                * draws.len() as u64;
            assert!(bins.entries.len() as u64 * 2 < full_scan_count);
            job.draw_bins = Some(Arc::clone(&bins));
            assert_eq!(job.scheduled_tile_draw_count(), bins.entries.len() as u64);
            for threads in [1, 4, 16] {
                assert_eq!(job.render(threads).unwrap().as_bytes(), expected.as_bytes());
            }

            let projection = job.into_projection().unwrap();
            assert!(Arc::ptr_eq(projection.draw_bins.as_ref().unwrap(), &bins));
            let bound = projection.bind(&camera, &draws).unwrap();
            assert!(Arc::ptr_eq(bound.draw_bins.as_ref().unwrap(), &bins));
            assert_eq!(bound.render(4).unwrap().as_bytes(), expected.as_bytes());

            let layout = projection.prepare_owned_bands(4, &expected).unwrap();
            let bands: Vec<_> = (0..layout.height.div_ceil(layout.band_rows))
                .map(|band| {
                    let rows = layout
                        .band_rows
                        .min(layout.height - band * layout.band_rows);
                    Mutex::new(vec![0u8; rows * layout.stride])
                })
                .collect();
            let next = AtomicUsize::new(0);
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        projection.render_owned_bands(
                            &bands,
                            &next,
                            layout.stride,
                            None,
                            |index| match draws[index] {
                                ThreeDDraw::Surface(SurfaceDraw {
                                    material: SurfaceMaterial::Texture(material),
                                    ..
                                }) => material,
                                _ => panic!("texture lookup used the wrong source command"),
                            },
                        );
                    });
                }
            });
            let actual: Vec<_> = bands
                .into_iter()
                .flat_map(|band| band.into_inner().unwrap())
                .collect();
            assert_eq!(actual, expected.as_bytes());
        }
    }

    /// Same prepared geometry, scratch, destination, and raster arithmetic;
    /// only the command schedule changes. Keep timing out of the normal gate.
    #[test]
    #[ignore = "same-invocation camera tile index throughput probe"]
    fn sparse_camera_tile_index_benchmark() {
        use std::hint::black_box;
        use std::time::Instant;

        fn median(samples: &mut [f64]) -> f64 {
            samples.sort_by(f64::total_cmp);
            samples[samples.len() / 2]
        }

        let camera = Camera::new(crate::camera::CameraConfig {
            resolution: (512, 288),
            samples: 2,
            background: color("#102030", 1.0),
            ..crate::camera::CameraConfig::default()
        })
        .unwrap();
        let draws: Vec<_> = (0..4096)
            .map(|index| {
                ThreeDDraw::TrueDot(TrueDotDraw::new(
                    [
                        (index % 128) as f64 * 0.1 - 6.35,
                        (index / 128) as f64 * 0.22 - 3.41,
                        0.0,
                    ],
                    0.018,
                    color("#40C0F0", 0.8),
                ))
            })
            .collect();
        let started = Instant::now();
        let mut job = ThreeDJob::new(&camera, &draws, Tiling::default()).unwrap();
        let prepare_ms = started.elapsed().as_secs_f64() * 1000.0;
        let bins = Arc::clone(job.draw_bins.as_ref().expect("sparse scene is indexed"));
        let index_bytes = (bins.starts.len() + bins.entries.len()) as u64 * 4
            + std::mem::size_of::<(TileBoundsBins, [usize; 2])>() as u64;
        let full_visits = (bins.starts.len() - 1) * draws.len();
        let mut destination = job.render(1).unwrap();
        let expected = destination.as_bytes().to_vec();
        assert!(job.disable_tile_draw_bins_for_test());
        job.render_into(1, &mut destination).unwrap();
        assert_eq!(destination.as_bytes(), expected);

        let mut indexed_ms = [0.0; 7];
        let mut full_scan_ms = [0.0; 7];
        let mut build_ms = [0.0; 7];
        for round in 0..7 {
            for indexed in if round % 2 == 0 {
                [true, false]
            } else {
                [false, true]
            } {
                job.draw_bins = Some(Arc::clone(&bins));
                if !indexed {
                    assert!(job.disable_tile_draw_bins_for_test());
                }
                let started = Instant::now();
                job.render_into(1, &mut destination).unwrap();
                let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(destination.as_bytes(), expected);
                if indexed {
                    indexed_ms[round] = elapsed_ms;
                } else {
                    full_scan_ms[round] = elapsed_ms;
                }
            }
            let mut budget = PreparationBudget::new(job.preparation_limits);
            budget.working_bytes = job.preparation_bytes - index_bytes;
            let started = Instant::now();
            let rebuilt = build_tile_draw_bins(
                black_box(&job.draws),
                camera.pixel_shape(),
                job.tiling.fine_tile,
                &mut budget,
            )
            .unwrap();
            build_ms[round] = started.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(rebuilt.entries, bins.entries);
        }
        let indexed_ms = median(&mut indexed_ms);
        let full_scan_ms = median(&mut full_scan_ms);
        eprintln!(
            "camera_tile_index sparse: draws={} tiles={} candidates={} full_scan_visits={} index_bytes={} prepare_ms={prepare_ms:.3} index_build_median_ms={:.3} indexed_median_ms={indexed_ms:.3} full_scan_median_ms={full_scan_ms:.3} speedup={:.3}x pixels_equal=true",
            draws.len(),
            bins.starts.len() - 1,
            bins.entries.len(),
            full_visits,
            index_bytes,
            median(&mut build_ms),
            full_scan_ms / indexed_ms,
        );

        // Isolate scheduling cost for small and differently dense command lists.
        // This deliberately excludes shading: the same pixels would be shaded
        // by either schedule. Time the actual admitted Binned-or-All schedule
        // against a direct slice walk; report index construction separately.
        let rectangles: Vec<_> = (0..18)
            .flat_map(|row| {
                (0..32).map(move |column| [column * 16, row * 16, column * 16 + 16, row * 16 + 16])
            })
            .collect();
        for (name, count, minimum_x) in [
            ("small", 16, 17.0),
            ("near_dense", 32, 17.0),
            ("above_half_density", 32, 241.0),
            ("half_density", 32, 257.0),
        ] {
            let draws: Vec<_> = (0..count)
                .map(|_| bounds_only_draw(Some([minimum_x, 0.0, 511.0, 287.0])))
                .collect();
            let selected_bins = build_tile_draw_bins(
                &draws,
                (512, 288),
                16,
                &mut PreparationBudget::new(ThreeDPreparationLimits::default()),
            );
            let index_admitted = selected_bins.is_some();
            let full_scan_visits = rectangles.len() * count;
            let selected_visits = selected_bins
                .as_ref()
                .map_or(full_scan_visits, |bins| bins.entries.len());
            let candidate_visits: usize = rectangles
                .iter()
                .map(|&rectangle| {
                    draws
                        .iter()
                        .filter(|draw| bounds_intersect(draw.bounds, rectangle))
                        .count()
                })
                .sum();
            let mut direct_ms = [0.0; 7];
            let mut selected_ms = [0.0; 7];
            let mut construction_ms = [0.0; 7];
            for round in 0..7 {
                for selected in if round % 2 == 0 {
                    [true, false]
                } else {
                    [false, true]
                } {
                    let started = Instant::now();
                    let mut hits = 0usize;
                    for _ in 0..64 {
                        for &rectangle in black_box(&rectangles) {
                            let source = black_box(&draws);
                            if selected {
                                let indices = match black_box(selected_bins.as_ref()) {
                                    Some(bins) => TileDrawIndices::Binned(
                                        bins.indices(rectangle[0] / 16, rectangle[1] / 16).iter(),
                                    ),
                                    None => TileDrawIndices::All(0..source.len()),
                                };
                                for index in black_box(indices) {
                                    hits += usize::from(bounds_intersect(
                                        source[index].bounds,
                                        rectangle,
                                    ));
                                }
                            } else {
                                for draw in source {
                                    hits += usize::from(bounds_intersect(draw.bounds, rectangle));
                                }
                            }
                        }
                    }
                    black_box(hits);
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0 / 64.0;
                    assert_eq!(hits, candidate_visits * 64);
                    if selected {
                        selected_ms[round] = elapsed_ms;
                    } else {
                        direct_ms[round] = elapsed_ms;
                    }
                }
                let started = Instant::now();
                for _ in 0..64 {
                    let mut budget = PreparationBudget::new(ThreeDPreparationLimits::default());
                    black_box(
                        build_tile_draw_bins(black_box(&draws), (512, 288), 16, &mut budget)
                            .map(|bins| bins.entries.len()),
                    );
                }
                construction_ms[round] = started.elapsed().as_secs_f64() * 1000.0 / 64.0;
            }
            eprintln!(
                "camera_tile_index {name}: draws={count} full_scan_visits={full_scan_visits} candidate_visits={candidate_visits} index_admitted={index_admitted} selected_visits={selected_visits} direct_scan_median_ms={:.6} selected_schedule_median_ms={:.6} index_build_median_ms={:.6} hits_equal=true",
                median(&mut direct_ms),
                median(&mut selected_ms),
                median(&mut construction_ms),
            );
        }
    }

    fn grid_surface_mesh(nu: u32, nv: u32) -> SurfaceMesh {
        let vertices = (0..nu)
            .flat_map(|u| {
                (0..nv).map(move |v| {
                    let x = f64::from(u) / f64::from(nu - 1);
                    let y = f64::from(v) / f64::from(nv - 1);
                    SurfaceVertex {
                        point: [(x - 0.5) * 12.0, (y - 0.5) * 7.0, f64::from(u % 3) * 0.08],
                        normal: [0.0, 0.0, 1.0],
                        color: LinearRgba {
                            r: x,
                            g: y,
                            b: 1.0 - x,
                            a: 0.7,
                        },
                        uv: [x, y],
                        opacity: 0.8,
                    }
                })
            })
            .collect();
        SurfaceMesh::from_uv_grid(vertices, (nu, nv)).unwrap()
    }

    fn overlapping_surface_mesh() -> SurfaceMesh {
        let source = grid_surface_mesh(12, 10);
        let offset = source.vertices.len() as u32;
        let mut vertices = source.vertices.clone();
        vertices.extend(source.vertices.iter().map(|vertex| SurfaceVertex {
            point: [
                vertex.point[0] + 0.15,
                vertex.point[1] - 0.25,
                vertex.point[2] + 0.4,
            ],
            color: LinearRgba {
                r: vertex.color.b,
                g: 1.0 - vertex.color.g,
                b: vertex.color.r,
                a: 0.45,
            },
            uv: [1.0 - vertex.uv[0], 1.0 - vertex.uv[1]],
            ..*vertex
        }));
        let mut indices = Vec::new();
        for triangle in source.indices.as_chunks::<3>().0 {
            indices.extend_from_slice(triangle);
            indices.extend(triangle.iter().map(|index| index + offset));
        }
        SurfaceMesh::new(vertices, indices).unwrap()
    }

    // These fixtures admit every eligible mesh, so retained rows equal the
    // table reservation. A partial-admission table also charges unused slots.
    fn triangle_index_bytes(bins: &TriangleTileBins) -> u64 {
        std::mem::size_of::<(TriangleTileBins, [usize; 2])>() as u64
            + bins.draws.len() as u64 * std::mem::size_of::<DrawTriangleBins>() as u64
            + bins
                .draws
                .iter()
                .map(|row| {
                    (row.tiles.starts.len() + row.tiles.entries.len()) as u64 * 4
                        + std::mem::size_of::<(TileBoundsBins, [usize; 2])>() as u64
                })
                .sum::<u64>()
    }

    fn owned_projection_pixels(
        projection: &PreparedThreeDProjection,
        draws: &[ThreeDDraw<'_>],
        threads: usize,
        destination: &FrameBuffer,
    ) -> Vec<u8> {
        let layout = projection
            .prepare_owned_bands(threads, destination)
            .unwrap();
        let bands: Vec<_> = (0..layout.height.div_ceil(layout.band_rows))
            .map(|band| {
                let rows = layout
                    .band_rows
                    .min(layout.height - band * layout.band_rows);
                Mutex::new(vec![0u8; rows * layout.stride])
            })
            .collect();
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    projection.render_owned_bands(&bands, &next, layout.stride, None, |index| {
                        match draws[index] {
                            ThreeDDraw::Surface(SurfaceDraw {
                                material: SurfaceMaterial::Texture(material),
                                ..
                            }) => material,
                            _ => panic!("texture lookup lost the original draw index"),
                        }
                    });
                });
            }
        });
        bands
            .into_iter()
            .flat_map(|band| band.into_inner().unwrap())
            .collect()
    }

    #[test]
    fn triangle_tile_bins_preserve_clipped_mesh_pixels_and_shared_captures() {
        let mesh = overlapping_surface_mesh();
        let image_mesh = grid_surface_mesh(2, 2);
        let texture = Texture::from_rgba8(
            2,
            2,
            &[
                255, 0, 0, 160, 0, 255, 0, 0, 0, 0, 255, 220, 255, 255, 0, 90,
            ],
            crate::texture::TextureEncoding::Linear,
        )
        .unwrap();
        let overlay = Texture::from_rgba8(
            1,
            1,
            &[20, 90, 160, 100],
            crate::texture::TextureEncoding::Linear,
        )
        .unwrap();
        for (samples, depth_test, textured, fine_tile) in [
            (1, false, false, 8),
            (2, true, false, 11),
            (4, false, true, 8),
            (4, true, true, 11),
        ] {
            let camera = Camera::new(crate::camera::CameraConfig {
                resolution: (67, 49),
                samples,
                background: color("#102030", 0.4),
                ..crate::camera::CameraConfig::default()
            })
            .unwrap();
            let mut surface = SurfaceDraw::new(&mesh);
            surface.depth_test = depth_test;
            surface.shading = [0.0; 3];
            surface.clip_planes[0] = [1.0, 0.0, 0.0, 0.5];
            surface.clip_planes[1] = [0.0, -1.0, 0.0, 0.9];
            if textured {
                surface.material =
                    SurfaceMaterial::Texture(TextureMaterial::surface(&texture, Some(&overlay)));
            }
            let draws = [
                ThreeDDraw::TrueDot(TrueDotDraw::new(
                    [0.0, 0.0, -0.5],
                    0.5,
                    color("#FFFFFF", 0.8),
                )),
                ThreeDDraw::Surface(surface),
                ThreeDDraw::Surface(SurfaceDraw::image(&image_mesh, &overlay)),
                ThreeDDraw::TrueDot(TrueDotDraw::glow(
                    [1.0, 0.5, 0.8],
                    0.4,
                    color("#E05070", 0.7),
                )),
            ];
            let tiling = Tiling {
                macro_tile: 32,
                fine_tile,
            };
            let mut job = ThreeDJob::new(&camera, &draws, tiling).unwrap();
            assert!(
                job.draw_bins.is_none(),
                "this exercises triangle indexing independently"
            );
            let bins = Arc::clone(job.triangle_bins.as_ref().unwrap());
            assert_eq!(bins.draws.len(), 1);
            assert_eq!(bins.draws[0].draw, 1);
            assert!(bins.draws[0].tiles.origin[0] > 0 && bins.draws[0].tiles.origin[1] > 0);
            assert!(bins.for_draw(0).is_none());
            assert!(
                bins.for_draw(2).is_none(),
                "two-triangle image keeps its direct slice loop"
            );
            let ProjectedPrimitive::Triangles { triangles, .. } = &job.draws[1].primitive else {
                unreachable!()
            };
            for row in 0..camera.pixel_height().div_ceil(fine_tile) {
                for column in 0..camera.pixel_width().div_ceil(fine_tile) {
                    let rectangle = [
                        column * fine_tile,
                        row * fine_tile,
                        ((column + 1) * fine_tile).min(camera.pixel_width()),
                        ((row + 1) * fine_tile).min(camera.pixel_height()),
                    ];
                    let expected: Vec<_> = triangles
                        .iter()
                        .enumerate()
                        .filter(|(_, triangle)| bounds_intersect(Some(triangle.bounds), rectangle))
                        .map(|(index, _)| index as u32)
                        .collect();
                    assert_eq!(bins.draws[0].tiles.indices(column, row), expected);
                }
            }
            assert!(job.disable_tile_triangle_bins_for_test());
            let expected = job.render(1).unwrap();
            job.triangle_bins = Some(Arc::clone(&bins));
            for threads in [1, 4, 16] {
                assert_eq!(job.render(threads).unwrap().as_bytes(), expected.as_bytes());
            }
            let projection = job.into_projection().unwrap();
            assert!(Arc::ptr_eq(
                projection.triangle_bins.as_ref().unwrap(),
                &bins
            ));
            let bound = projection.bind(&camera, &draws).unwrap();
            assert!(Arc::ptr_eq(bound.triangle_bins.as_ref().unwrap(), &bins));
            assert_eq!(bound.render(4).unwrap().as_bytes(), expected.as_bytes());
            for threads in [1, 4, 16] {
                assert_eq!(
                    owned_projection_pixels(&projection, &draws, threads, &expected),
                    expected.as_bytes()
                );
            }
        }
    }

    #[test]
    fn triangle_tile_bins_fall_back_per_draw_and_preserve_owned_admission() {
        let camera = Camera::new(crate::camera::CameraConfig {
            resolution: (64, 48),
            samples: 2,
            ..crate::camera::CameraConfig::default()
        })
        .unwrap();
        let mesh = grid_surface_mesh(10, 8);
        let mut surface = SurfaceDraw::new(&mesh);
        surface.shading = [0.0; 3];
        surface.depth_test = false;
        let mut localized = grid_surface_mesh(8, 8);
        for vertex in &mut localized.vertices {
            vertex.point = [
                4.0 + vertex.point[0] * 0.003,
                2.0 + vertex.point[1] * 0.003,
                vertex.point[2] * 0.003,
            ];
        }
        let draws = [
            ThreeDDraw::Surface(surface),
            ThreeDDraw::Surface(SurfaceDraw::new(&localized)),
            ThreeDDraw::Surface(surface),
        ];
        let mut job = ThreeDJob::new(&camera, &draws, Tiling::default()).unwrap();
        let bins = Arc::clone(job.triangle_bins.as_ref().unwrap());
        assert_eq!(bins.draws.len(), 2);
        assert!(bins.for_draw(0).is_some());
        assert!(
            bins.for_draw(1).is_none(),
            "a mesh wholly inside one tile saves no triangle visits"
        );
        assert!(
            bins.for_draw(2).is_some(),
            "a refused mesh cannot shift later source draw IDs"
        );
        assert_eq!(
            tile_span_count(
                job.draws[1].bounds,
                camera.pixel_shape(),
                job.tiling.fine_tile
            ),
            1
        );
        let mut unchanged = PreparationBudget::new(ThreeDPreparationLimits::default());
        unchanged.working_bytes = 123;
        assert!(
            build_triangle_tile_bins(
                &job.draws[1..2],
                camera.pixel_shape(),
                job.tiling.fine_tile,
                &mut unchanged
            )
            .is_none()
        );
        assert_eq!(unchanged.working_bytes, 123);
        let base_bytes = job.preparation_bytes() - triangle_index_bytes(&bins);
        let owner_bytes = projection_owner_bytes(&job.draws).unwrap();
        assert!(job.disable_tile_triangle_bins_for_test());
        let expected = job.render(1).unwrap();
        let limits = ThreeDPreparationLimits {
            max_working_bytes: base_bytes + owner_bytes,
            ..ThreeDPreparationLimits::default()
        };
        let tight = ThreeDJob::new_with_limits(&camera, &draws, Tiling::default(), limits).unwrap();
        assert!(tight.triangle_bins.is_none());
        assert_eq!(tight.preparation_bytes(), base_bytes);
        let projection = tight
            .into_projection()
            .expect("optional indexes cannot consume owned admission");
        assert_eq!(projection.preparation_bytes, limits.max_working_bytes);
        assert_eq!(
            projection
                .bind(&camera, &draws)
                .unwrap()
                .render(4)
                .unwrap()
                .as_bytes(),
            expected.as_bytes()
        );

        let first = &bins.draws[0].tiles;
        let first_bytes = (first.starts.len() + first.entries.len()) as u64 * 4
            + std::mem::size_of::<(TileBoundsBins, [usize; 2])>() as u64;
        let table_bytes = std::mem::size_of::<(TriangleTileBins, [usize; 2])>() as u64
            + 2 * std::mem::size_of::<DrawTriangleBins>() as u64;
        let partial = ThreeDJob::new_with_limits(
            &camera,
            &draws,
            Tiling::default(),
            ThreeDPreparationLimits {
                max_working_bytes: base_bytes + owner_bytes + table_bytes + first_bytes,
                ..limits
            },
        )
        .unwrap();
        let partial_bins = partial.triangle_bins.as_ref().unwrap();
        assert_eq!(partial_bins.draws.len(), 1);
        assert!(partial_bins.for_draw(0).is_some());
        assert!(partial_bins.for_draw(1).is_none());
        assert!(
            partial_bins.for_draw(2).is_none(),
            "aggregate budget leaves only the first mesh indexed"
        );
        assert_eq!(partial.render(4).unwrap().as_bytes(), expected.as_bytes());
        assert_eq!(
            partial
                .into_projection()
                .unwrap()
                .bind(&camera, &draws)
                .unwrap()
                .render(4)
                .unwrap()
                .as_bytes(),
            expected.as_bytes()
        );
    }

    #[test]
    #[ignore = "same-invocation single-mesh triangle index throughput probe"]
    fn single_mesh_triangle_index_benchmark() {
        use std::time::Instant;
        let camera = Camera::new(crate::camera::CameraConfig {
            resolution: (512, 288),
            samples: 2,
            ..crate::camera::CameraConfig::default()
        })
        .unwrap();
        let mesh = grid_surface_mesh(97, 55);
        let mut surface = SurfaceDraw::new(&mesh);
        surface.shading = [0.0; 3];
        let mut draws = vec![ThreeDDraw::Surface(surface)];
        for index in 0..31 {
            draws.push(ThreeDDraw::TrueDot(TrueDotDraw::new(
                [(index % 8) as f64 - 3.5, (index / 8) as f64 - 1.5, 0.3],
                0.018,
                color("#40C0F0", 0.8),
            )));
        }
        let started = Instant::now();
        let mut job = ThreeDJob::new(&camera, &draws, Tiling::default()).unwrap();
        let prepare_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert!(
            job.draw_bins.is_some(),
            "both benchmark arms retain the command index already on main"
        );
        let bins = Arc::clone(job.triangle_bins.as_ref().unwrap());
        let tiles = &bins.draws[0].tiles;
        let ProjectedPrimitive::Triangles { triangles, .. } = &job.draws[0].primitive else {
            unreachable!()
        };
        let triangle_count = triangles.len();
        let full_visits = triangle_count * (tiles.starts.len() - 1);
        let index_bytes = triangle_index_bytes(&bins);
        let mut destination = job.render(1).unwrap();
        let expected = destination.as_bytes().to_vec();
        assert!(job.disable_tile_triangle_bins_for_test());
        job.render_into(1, &mut destination).unwrap();
        assert_eq!(destination.as_bytes(), expected);
        let mut indexed_ms = [0.0; 7];
        let mut scan_ms = [0.0; 7];
        let mut build_ms = [0.0; 7];
        for round in 0..7 {
            for indexed in if round % 2 == 0 {
                [true, false]
            } else {
                [false, true]
            } {
                job.triangle_bins = Some(Arc::clone(&bins));
                if !indexed {
                    assert!(job.disable_tile_triangle_bins_for_test());
                }
                let started = Instant::now();
                job.render_into(1, &mut destination).unwrap();
                let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(destination.as_bytes(), expected);
                if indexed {
                    indexed_ms[round] = elapsed;
                } else {
                    scan_ms[round] = elapsed;
                }
            }
            let mut budget = PreparationBudget::new(job.preparation_limits);
            budget.working_bytes = job.preparation_bytes - index_bytes;
            let started = Instant::now();
            let rebuilt = build_triangle_tile_bins(
                &job.draws,
                camera.pixel_shape(),
                job.tiling.fine_tile,
                &mut budget,
            )
            .unwrap();
            build_ms[round] = started.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(rebuilt.draws[0].tiles.entries, tiles.entries);
        }
        indexed_ms.sort_by(f64::total_cmp);
        scan_ms.sort_by(f64::total_cmp);
        build_ms.sort_by(f64::total_cmp);
        eprintln!(
            "camera_triangle_index single_mesh: triangles={triangle_count} dot_markers=31 command_index=true tiles={} candidates={} full_scan_visits={full_visits} index_bytes={index_bytes} prepare_ms={prepare_ms:.3} index_build_median_ms={:.3} indexed_median_ms={:.3} full_scan_median_ms={:.3} speedup={:.3}x pixels_equal=true",
            tiles.starts.len() - 1,
            tiles.entries.len(),
            build_ms[3],
            indexed_ms[3],
            scan_ms[3],
            scan_ms[3] / indexed_ms[3]
        );
    }

    fn compiled_vector<'a>(job: &'a ThreeDJob<'_>) -> &'a CompiledVector {
        job.draws
            .first()
            .and_then(|draw| match &draw.primitive {
                CompiledPrimitive::Vector(vector) => Some(vector.get()),
                CompiledPrimitive::Triangles { .. } | CompiledPrimitive::DotCloud { .. } => None,
            })
            .expect("fixture must compile as a retained vector")
    }

    fn path_points(corners: &[Vec3], closed: bool) -> Vec<Vec3> {
        let mut points = vec![corners[0]];
        let end = corners.len() + usize::from(closed);
        for index in 1..end {
            let next = corners[index % corners.len()];
            let previous = points[points.len() - 1];
            points.push([
                0.5 * (previous[0] + next[0]),
                0.5 * (previous[1] + next[1]),
                0.5 * (previous[2] + next[2]),
            ]);
            points.push(next);
        }
        points
    }

    fn vector_plan(
        points: &[Vec3],
        fill: [f32; 4],
        stroke: [f32; 4],
        stroke_width: f32,
        camera_revision: u64,
        configure: impl FnOnce(&mut Uniforms),
    ) -> RenderPlan {
        let mut buffer = RecordBuffer::new(RecordSchema::vmobject(), points.len()).unwrap();
        for (index, point) in points.iter().enumerate() {
            buffer.write(
                index,
                "point",
                &[point[0] as f32, point[1] as f32, point[2] as f32],
            );
            buffer.write(index, "fill_rgba", &fill);
            buffer.write(index, "stroke_rgba", &stroke);
            buffer.write(index, "stroke_width", &[stroke_width]);
            buffer.write(index, "fill_border_width", &[0.0]);
        }
        let mut stage = Stage::new();
        let mob = stage.add(Mobject::from_buffer(buffer));
        configure(stage.uniforms_mut(mob).expect("live mobject"));
        stage.add_to_scene(mob).expect("rooted");
        let mut plan = RenderPlan::new();
        plan.sync(&stage, camera_revision)
            .expect("valid vector fixture");
        plan
    }

    fn variable_stroke_vector_plan(
        points: &[Vec3],
        stroke: [f32; 4],
        widths: [f32; 2],
        camera_revision: u64,
        configure: impl FnOnce(&mut Uniforms),
    ) -> RenderPlan {
        let mut buffer = RecordBuffer::new(RecordSchema::vmobject(), points.len()).unwrap();
        let denominator = points.len().saturating_sub(1).max(1) as f32;
        for (index, point) in points.iter().enumerate() {
            let alpha = index as f32 / denominator;
            let width = widths[0] + (widths[1] - widths[0]) * alpha;
            buffer.write(
                index,
                "point",
                &[point[0] as f32, point[1] as f32, point[2] as f32],
            );
            buffer.write(index, "fill_rgba", &[0.0; 4]);
            buffer.write(index, "stroke_rgba", &stroke);
            buffer.write(index, "stroke_width", &[width]);
            buffer.write(index, "fill_border_width", &[0.0]);
        }
        let mut stage = Stage::new();
        let mob = stage.add(Mobject::from_buffer(buffer));
        configure(stage.uniforms_mut(mob).expect("live mobject"));
        stage.add_to_scene(mob).expect("rooted");
        let mut plan = RenderPlan::new();
        plan.sync(&stage, camera_revision)
            .expect("valid variable-width vector fixture");
        plan
    }

    fn assert_covered_stroke_samples_inside_bounds(job: &ThreeDJob<'_>) {
        const GRID: u32 = 4;
        for draw in &job.draws {
            let CompiledPrimitive::Vector(vector) = &draw.primitive else {
                continue;
            };
            let bounds = draw.bounds.expect("visible vector bounds");
            for y in 0..job.camera.pixel_height() {
                for x in 0..job.camera.pixel_width() {
                    for sample_y in 0..GRID {
                        for sample_x in 0..GRID {
                            let point = [
                                f64::from(x) + (f64::from(sample_x) + 0.5) / f64::from(GRID),
                                f64::from(y) + (f64::from(sample_y) + 0.5) / f64::from(GRID),
                            ];
                            let covered = vector_stroke_sample(job.camera, vector.get(), point)
                                .is_some_and(|sample| sample.0 > 0.0);
                            if covered {
                                assert!(
                                    point[0] >= bounds[0]
                                        && point[0] <= bounds[2]
                                        && point[1] >= bounds[1]
                                        && point[1] <= bounds[3],
                                    "covered perspective-stroke sample {point:?} escaped {bounds:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    fn gradient_vector_plan(
        points: &[Vec3],
        fill_start: [f32; 4],
        fill_end: [f32; 4],
        camera_revision: u64,
        configure: impl FnOnce(&mut Uniforms),
    ) -> RenderPlan {
        let mut buffer = RecordBuffer::new(RecordSchema::vmobject(), points.len()).unwrap();
        for (index, point) in points.iter().enumerate() {
            buffer.write(
                index,
                "point",
                &[point[0] as f32, point[1] as f32, point[2] as f32],
            );
            // Author the complete record ramp. Changing only the last row
            // describes an endpoint color peak, not a ramp once all records
            // reach the renderer. Keep the clipping test's interior-color
            // threshold and exact clipped/unclipped pixel comparison intact.
            let alpha = index as f32 / points.len().saturating_sub(1).max(1) as f32;
            let fill: [f32; 4] = std::array::from_fn(|lane| {
                fill_start[lane] + (fill_end[lane] - fill_start[lane]) * alpha
            });
            buffer.write(index, "fill_rgba", &fill);
            buffer.write(index, "stroke_rgba", &[0.0; 4]);
            buffer.write(index, "stroke_width", &[0.0]);
            buffer.write(index, "fill_border_width", &[0.0]);
        }
        let mut stage = Stage::new();
        let mob = stage.add(Mobject::from_buffer(buffer));
        configure(stage.uniforms_mut(mob).expect("live mobject"));
        stage.add_to_scene(mob).expect("rooted");
        let mut plan = RenderPlan::new();
        plan.sync(&stage, camera_revision)
            .expect("valid gradient vector fixture");
        plan
    }

    #[test]
    fn uv_grid_indices_match_the_reference_pattern() {
        let vertices = (0..6)
            .map(|index| {
                vertex(
                    [f64::from(index), 0.0, 0.0],
                    [0.0, 0.0, 1.0],
                    color("#FFFFFF", 1.0),
                )
            })
            .collect();
        let mesh = SurfaceMesh::from_uv_grid(vertices, (3, 2)).expect("grid");
        assert_eq!(mesh.indices(), &[0, 2, 1, 1, 2, 3, 2, 4, 3, 3, 4, 5]);
        assert_eq!(mesh.resolution(), Some((3, 2)));
    }

    #[test]
    fn invalid_mesh_and_dot_inputs_fail_closed() {
        let white = color("#FFFFFF", 1.0);
        let vertices = vec![
            vertex([0.0, 0.0, 0.0], [0.0, 0.0, 1.0], white),
            vertex([1.0, 0.0, 0.0], [0.0, 0.0, 1.0], white),
            vertex([0.0, 1.0, 0.0], [0.0, 0.0, 1.0], white),
        ];
        assert_eq!(
            SurfaceMesh::new(vertices.clone(), vec![0, 1]),
            Err(ThreeDError::IncompleteTriangle)
        );
        assert_eq!(
            SurfaceMesh::new(vertices.clone(), vec![0, 1, 3]),
            Err(ThreeDError::IndexOutOfBounds)
        );
        assert_eq!(
            SurfaceMesh::from_uv_grid(vertices, (2, 2)),
            Err(ThreeDError::ResolutionMismatch)
        );

        let camera = camera();
        let invalid_radius = [ThreeDDraw::TrueDot(TrueDotDraw::new([0.0; 3], -0.1, white))];
        assert_eq!(
            ThreeDJob::new(&camera, &invalid_radius, Tiling::default())
                .expect_err("negative-radius dot must be rejected"),
            ThreeDError::InvalidRadius
        );
        for radius in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let draws = [ThreeDDraw::TrueDot(TrueDotDraw::new(
                [0.0; 3], radius, white,
            ))];
            assert_eq!(
                ThreeDJob::new(&camera, &draws, Tiling::default())
                    .expect_err("non-finite dot radius must be rejected"),
                ThreeDError::NonFinite
            );
        }
        let mut dot = TrueDotDraw::new([0.0; 3], 1.0, white);
        dot.anti_alias_width = -1.0;
        assert_eq!(
            ThreeDJob::new(&camera, &[ThreeDDraw::TrueDot(dot)], Tiling::default())
                .expect_err("negative AA width must be rejected"),
            ThreeDError::InvalidAntiAliasWidth
        );
    }

    #[test]
    fn a_job_with_a_bloom_renders_its_plain_frame_then_blooms_it() {
        // FrankenLife FL-019: the CPU route blooms its raw frame after the
        // raster, at any thread count; a job without a bloom has none.
        use crate::bloom::Bloom;

        let camera = camera();
        let white = color("#FFFFFF", 1.0);
        let draws = [ThreeDDraw::TrueDot(TrueDotDraw::glow(
            [0.0, 0.0, 0.5],
            0.4,
            white,
        ))];
        let plain = ThreeDJob::new(&camera, &draws, Tiling::default()).expect("job");
        assert!(plain.bloom().is_none());
        let bloom = Bloom::new(0.3, 2.0).expect("bloom");
        let bloomed = ThreeDJob::new(&camera, &draws, Tiling::default())
            .expect("job")
            .with_bloom(bloom.clone());
        assert_eq!(bloomed.bloom(), Some(&bloom));
        let unbloomed = plain.render(1).expect("frame");
        let mut expected = unbloomed.clone();
        bloom.apply(&mut expected, 1).expect("blooms");
        assert_ne!(expected.as_bytes(), unbloomed.as_bytes());
        for threads in [1, 4] {
            assert_eq!(
                bloomed.render(threads).expect("frame").as_bytes(),
                expected.as_bytes(),
                "{threads}"
            );
        }
    }

    /// `count` dots meeting every case a true dot meets, from a fixed
    /// generator: inside the frame, across its edges (the clipper), wholly
    /// outside it, behind the camera, of zero radius, and overlapping.
    fn cloud_dots(camera: &Camera, count: usize, seed: u64) -> Vec<CloudDot> {
        let mut state = seed;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        let behind = add(camera.location(), [0.0, 0.0, 5.0]);
        (0..count)
            .map(|index| {
                let (center, radius) = match index % 9 {
                    // Behind the camera.
                    0 => (add(behind, [next() - 0.5, next() - 0.5, 0.0]), 0.5),
                    1 => ([next() * 4.0 - 2.0, next() * 3.0 - 1.5, 0.0], 0.0),
                    // Wholly outside the frame.
                    2 => ([30.0 + next(), next() * 4.0, 0.0], 0.4),
                    // Across an edge (half width 7.1, half height 4).
                    3 => ([7.0 + next() * 0.4, next() * 6.0 - 3.0, 0.0], 0.6),
                    4 => ([next() * 10.0 - 5.0, -4.1 + next() * 0.3, 0.5], 0.5),
                    _ => (
                        [next() * 12.0 - 6.0, next() * 7.0 - 3.5, next() * 2.0 - 1.0],
                        0.05 + next() * 0.6,
                    ),
                };
                CloudDot {
                    center,
                    radius,
                    color: LinearRgba {
                        r: next(),
                        g: next(),
                        b: next(),
                        a: 0.2 + 0.8 * next(),
                    },
                }
            })
            .collect()
    }

    /// The true dot of `dot` in a cloud of `glow_factor`, `anti_alias_width`,
    /// `shading` and `depth_test`, built field by field (the oracle does not
    /// use [`DotCloudDraw::true_dot`]).
    fn true_dot_of(
        dot: CloudDot,
        glow_factor: f64,
        anti_alias_width: f64,
        shading: Vec3,
        depth_test: bool,
    ) -> TrueDotDraw {
        TrueDotDraw {
            glow_factor,
            anti_alias_width,
            shading,
            depth_test,
            ..TrueDotDraw::new(dot.center, dot.radius, dot.color)
        }
    }

    /// `draws` with each cloud replaced by its true dots, in its place.
    fn with_clouds_as_true_dots<'a>(draws: &[ThreeDDraw<'a>]) -> Vec<ThreeDDraw<'a>> {
        let mut out = Vec::new();
        for &draw in draws {
            match draw {
                ThreeDDraw::DotCloud(cloud) => out.extend(cloud.dots.iter().map(|&dot| {
                    ThreeDDraw::TrueDot(true_dot_of(
                        dot,
                        cloud.glow_factor,
                        cloud.anti_alias_width,
                        cloud.shading,
                        cloud.depth_test,
                    ))
                })),
                other => out.push(other),
            }
        }
        out
    }

    #[test]
    fn a_dot_cloud_renders_exactly_its_true_dots() {
        // FrankenLife FL-033: a cloud is its true dots, in its place, on the
        // CPU route, byte for byte, at any thread count and with a bloom.
        use crate::bloom::Bloom;

        let camera = Camera::new(crate::camera::CameraConfig {
            resolution: (96, 54),
            samples: 4,
            background: color("#050810", 1.0),
            ..crate::camera::CameraConfig::default()
        })
        .expect("camera");
        let plain = cloud_dots(&camera, 700, 1);
        let lit = cloud_dots(&camera, 300, 2);
        let backdrop = full_triangle(-1.5, color("#203040", 1.0));
        let draws = [
            ThreeDDraw::Surface(SurfaceDraw::new(&backdrop)),
            ThreeDDraw::DotCloud(DotCloudDraw::new(&plain)),
            ThreeDDraw::TrueDot(TrueDotDraw::glow(
                [0.5, 0.2, 0.3],
                1.2,
                color("#FFAA00", 0.8),
            )),
            ThreeDDraw::DotCloud(DotCloudDraw::new(&[])),
            ThreeDDraw::DotCloud(DotCloudDraw {
                shading: [0.4, 0.3, 0.2],
                depth_test: true,
                anti_alias_width: 1.25,
                ..DotCloudDraw::glow(&lit)
            }),
        ];
        let true_dots = with_clouds_as_true_dots(&draws);
        // The backdrop and the true dot, then the clouds' dots.
        assert_eq!(true_dots.len(), 2 + plain.len() + lit.len());

        // The true dots meet the clipper, the empty cases and plain pairs.
        let oracle = ThreeDJob::new(&camera, &true_dots, Tiling::default()).expect("true dots");
        let rows = oracle
            .draws
            .iter()
            .filter_map(|draw| match &draw.primitive {
                ProjectedPrimitive::Triangles {
                    triangles,
                    shader: Shader::Dot { .. },
                } => Some(triangles.len()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(rows.contains(&0) && rows.contains(&2), "{rows:?}");
        assert!(
            rows.iter().any(|&rows| rows != 0 && rows != 2),
            "no clipped dot"
        );

        for threads in [1, 3] {
            let cloud = ThreeDJob::new_with_threads(
                &camera,
                &draws,
                Tiling::default(),
                ThreeDPreparationLimits::default(),
                threads,
            )
            .expect("cloud job");
            // One command a cloud, holding no rows.
            assert_eq!(cloud.draws.len(), draws.len());
            assert_eq!(cloud.clouds.len(), 3);
            for render_threads in [1, 4] {
                assert_eq!(
                    cloud.render(render_threads).expect("cloud").as_bytes(),
                    oracle.render(render_threads).expect("true dots").as_bytes(),
                    "threads {threads}, render threads {render_threads}"
                );
            }
        }
        let bloom = Bloom::new(0.3, 2.0).expect("bloom");
        assert_eq!(
            ThreeDJob::new(&camera, &draws, Tiling::default())
                .expect("cloud job")
                .with_bloom(bloom.clone())
                .render(2)
                .expect("cloud")
                .as_bytes(),
            ThreeDJob::new(&camera, &true_dots, Tiling::default())
                .expect("true dots")
                .with_bloom(bloom)
                .render(2)
                .expect("true dots")
                .as_bytes(),
        );
    }

    #[test]
    fn a_dot_cloud_is_refused_as_its_true_dots_are() {
        let camera = camera();
        let fine = cloud_dots(&camera, 40, 3);
        let mut cases: Vec<(&str, Vec<CloudDot>, DotCloudDraw<'static>)> = Vec::new();
        let template = DotCloudDraw::new(&[]);
        for (label, at, change) in [
            ("nan center", 7, 0),
            ("infinite radius", 0, 1),
            ("nan alpha", 39, 2),
            ("negative radius", 12, 3),
            ("a nan before a negative radius", 5, 4),
            ("a negative radius before a nan", 6, 5),
        ] {
            let mut dots = fine.clone();
            match change {
                0 => dots[at].center[1] = f64::NAN,
                1 => dots[at].radius = f64::INFINITY,
                2 => dots[at].color.a = f64::NAN,
                3 => dots[at].radius = -0.25,
                4 => {
                    dots[at].radius = -0.25;
                    dots[at - 3].color.g = f64::NAN;
                }
                _ => {
                    dots[at].radius = -0.25;
                    dots[at + 3].color.g = f64::NAN;
                }
            }
            cases.push((label, dots, template));
        }
        for (label, cloud) in [
            (
                "nan glow",
                DotCloudDraw {
                    glow_factor: f64::NAN,
                    ..template
                },
            ),
            (
                "infinite shading",
                DotCloudDraw {
                    shading: [0.0, f64::INFINITY, 0.0],
                    ..template
                },
            ),
            (
                "negative aa",
                DotCloudDraw {
                    anti_alias_width: -1.0,
                    ..template
                },
            ),
            (
                "nan aa",
                DotCloudDraw {
                    anti_alias_width: f64::NAN,
                    ..template
                },
            ),
        ] {
            cases.push((label, fine.clone(), cloud));
        }
        for (label, dots, shared) in &cases {
            let cloud = DotCloudDraw { dots, ..*shared };
            let draws = [ThreeDDraw::DotCloud(cloud)];
            let expected = ThreeDJob::new(
                &camera,
                &with_clouds_as_true_dots(&draws),
                Tiling::default(),
            )
            .expect_err("the true dots are refused");
            assert_eq!(
                ThreeDJob::new(&camera, &draws, Tiling::default()).expect_err(label),
                expected,
                "{label}"
            );
        }
        // An empty cloud has no dot to refuse, as no true dots have none.
        let empty = [ThreeDDraw::DotCloud(DotCloudDraw {
            anti_alias_width: -1.0,
            glow_factor: f64::NAN,
            ..template
        })];
        assert!(ThreeDJob::new(&camera, &empty, Tiling::default()).is_ok());
    }

    #[test]
    fn a_dot_cloud_counts_its_dots_and_their_rows_as_its_true_dots() {
        let camera = camera();
        let dots = cloud_dots(&camera, 30, 4);
        let backdrop = full_triangle(-1.0, color("#102030", 1.0));
        let draws = [
            ThreeDDraw::Surface(SurfaceDraw::new(&backdrop)),
            ThreeDDraw::DotCloud(DotCloudDraw::new(&dots)),
        ];
        let true_dots = with_clouds_as_true_dots(&draws);
        // Each dot is a draw row: the limit of the true dots' draws is the
        // cloud's.
        for max_draws in [30, 31, 32] {
            let limits = ThreeDPreparationLimits {
                max_draws,
                ..ThreeDPreparationLimits::default()
            };
            assert_eq!(
                ThreeDJob::new_with_limits(&camera, &draws, Tiling::default(), limits).err(),
                ThreeDJob::new_with_limits(&camera, &true_dots, Tiling::default(), limits).err(),
                "max draws {max_draws}"
            );
        }
        // Their triangle rows are counted when the CPU route makes them: the
        // job of the true dots refuses what the cloud's frame cannot hold.
        let rows = ThreeDJob::new(&camera, &true_dots, Tiling::default())
            .expect("true dots")
            .draws
            .iter()
            .map(slot_triangles)
            .sum::<usize>() as u64;
        for max_raster_triangles in [rows - 1, rows] {
            let limits = ThreeDPreparationLimits {
                max_raster_triangles,
                ..ThreeDPreparationLimits::default()
            };
            let cloud = ThreeDJob::new_with_limits(&camera, &draws, Tiling::default(), limits)
                .expect("the cloud's rows are not made yet");
            match ThreeDJob::new_with_limits(&camera, &true_dots, Tiling::default(), limits) {
                Ok(oracle) => assert_eq!(
                    cloud.render(2).expect("fits").as_bytes(),
                    oracle.render(2).expect("fits").as_bytes()
                ),
                Err(ThreeDError::PreparationLimitExceeded { .. }) => {
                    assert_eq!(
                        cloud.render(2).expect_err("too many rows"),
                        FrameError::TooLarge
                    );
                }
                Err(error) => panic!("{error:?}"),
            }
        }
        // A retained projection holds no cloud.
        assert_eq!(
            ThreeDJob::new(&camera, &draws, Tiling::default())
                .expect("cloud job")
                .into_projection()
                .err(),
            Some(ThreeDError::ProjectionMismatch)
        );
    }

    #[test]
    fn zero_radius_dots_have_no_coverage_or_depth_and_keep_validation() {
        let camera = camera();
        let white = color("#FFFFFF", 1.0);
        let mut visible = TrueDotDraw::new([0.0, 0.0, -0.5], 1.0, white);
        visible.depth_test = true;
        let expected = ThreeDJob::new(&camera, &[ThreeDDraw::TrueDot(visible)], Tiling::default())
            .expect("visible dot")
            .render(1)
            .expect("visible frame");
        let background = ThreeDJob::new(&camera, &[], Tiling::default())
            .expect("empty scene")
            .render(1)
            .expect("background frame");
        assert_ne!(expected.as_bytes(), background.as_bytes());
        for radius in [0.0, -0.0] {
            let mut zero = TrueDotDraw::glow([0.0, 0.0, 0.5], radius, white);
            zero.depth_test = true;
            zero.shading = [0.5, 0.1, 0.2];
            let draws = [ThreeDDraw::TrueDot(zero)];
            let job = ThreeDJob::new_with_limits(
                &camera,
                &draws,
                Tiling::default(),
                ThreeDPreparationLimits {
                    max_raster_triangles: 0,
                    ..ThreeDPreparationLimits::default()
                },
            )
            .expect("zero-radius dot needs no triangles");
            assert!(job.draws[0].bounds.is_none());
            assert_eq!(job.scheduled_tile_draw_count(), 0);
            for threads in [1, 4, 16] {
                assert_eq!(
                    job.render(threads).expect("invisible dot").as_bytes(),
                    background.as_bytes()
                );
                let mixed = [ThreeDDraw::TrueDot(zero), ThreeDDraw::TrueDot(visible)];
                let actual = ThreeDJob::new(&camera, &mixed, Tiling::default())
                    .expect("mixed dots")
                    .render(threads)
                    .expect("visible dot behind zero-radius dot");
                assert_eq!(actual.as_bytes(), expected.as_bytes());
            }
            zero.anti_alias_width = -1.0;
            assert_eq!(
                ThreeDJob::new(&camera, &[ThreeDDraw::TrueDot(zero)], Tiling::default())
                    .expect_err("zero radius does not bypass AA validation"),
                ThreeDError::InvalidAntiAliasWidth
            );
            zero.anti_alias_width = 2.0;
            zero.center[0] = f64::NAN;
            assert_eq!(
                ThreeDJob::new(&camera, &[ThreeDDraw::TrueDot(zero)], Tiling::default())
                    .expect_err("zero radius does not bypass finite validation"),
                ThreeDError::NonFinite
            );
        }
    }

    #[test]
    fn uv_grid_index_preflight_checks_exact_capacity_and_allocation_boundaries() {
        let exact = checked_uv_grid_layout((65_536, 65_536));
        assert_eq!(
            exact,
            Ok((
                u64::from(u32::MAX) + 1,
                u64::from(65_535u32) * u64::from(65_535u32) * 6,
            ))
        );

        let vertices = u64::from(65_537u32) * u64::from(65_536u32);
        assert_eq!(
            checked_uv_grid_layout((65_537, 65_536)),
            Err(ThreeDError::VertexCapacityExceeded { vertices })
        );

        let indices = u64::try_from(usize::MAX).unwrap_or(u64::MAX);
        assert_eq!(
            allocate_indices(indices),
            Err(ThreeDError::AllocationFailed { indices })
        );
    }

    #[test]
    fn preparation_limits_accept_exact_vector_counts_and_preserve_frame_bits() {
        let camera = camera();
        let points = path_points(
            &[
                [-1.0, -1.0, 0.0],
                [1.0, -1.0, 0.0],
                [1.0, 1.0, 0.0],
                [-1.0, 1.0, 0.0],
            ],
            true,
        );
        let plan = vector_plan(
            &points,
            [0.2, 0.4, 0.6, 1.0],
            [0.9, 0.3, 0.1, 1.0],
            2.0,
            camera.revision(),
            |_| {},
        );
        let draws = [ThreeDDraw::Vector(VectorDraw::new(&plan, 0))];
        let baseline = ThreeDJob::new(&camera, &draws, Tiling::default()).expect("default job");
        let baseline_vector = compiled_vector(&baseline);
        let curves = u64::try_from(baseline_vector.curves.len()).expect("curve count fits u64");
        let pieces = u64::try_from(baseline_vector.fill.len()).expect("piece count fits u64");
        let working_bytes = baseline.preparation_bytes();
        assert!(
            curves > 0 && pieces > 0,
            "fixture must exercise both limits"
        );

        let exact = ThreeDPreparationLimits {
            max_draws: 1,
            max_projected_curves: curves,
            max_fill_pieces: pieces,
            max_raster_triangles: 0,
            max_working_bytes: working_bytes,
        };
        let bounded = ThreeDJob::new_with_limits(&camera, &draws, Tiling::default(), exact)
            .expect("exact row limits");
        assert_eq!(compiled_vector(&bounded).curves.len(), curves as usize);
        assert_eq!(compiled_vector(&bounded).fill.len(), pieces as usize);
        let baseline_frame = baseline.render(1).expect("baseline frame");
        let bounded_frame = bounded.render(1).expect("bounded frame");
        assert_eq!(baseline_frame.plane(0), bounded_frame.plane(0));

        let byte_error = ThreeDJob::new_with_limits(
            &camera,
            &draws,
            Tiling::default(),
            ThreeDPreparationLimits {
                max_working_bytes: working_bytes - 1,
                ..exact
            },
        )
        .expect_err("one byte below the exact preparation boundary");
        assert!(matches!(
            byte_error,
            ThreeDError::PreparationLimitExceeded {
                resource: "preparation working bytes",
                limit,
                requested,
            } if limit == working_bytes - 1 && requested > limit
        ));

        let curve_error = ThreeDJob::new_with_limits(
            &camera,
            &draws,
            Tiling::default(),
            ThreeDPreparationLimits {
                max_projected_curves: curves - 1,
                ..exact
            },
        )
        .expect_err("one curve below the exact boundary");
        assert!(matches!(
            curve_error,
            ThreeDError::PreparationLimitExceeded {
                resource: "projected curves",
                limit,
                requested,
            } if limit == curves - 1 && requested > limit
        ));

        let fill_error = ThreeDJob::new_with_limits(
            &camera,
            &draws,
            Tiling::default(),
            ThreeDPreparationLimits {
                max_fill_pieces: pieces - 1,
                ..exact
            },
        )
        .expect_err("one fill piece below the exact boundary");
        assert!(matches!(
            fill_error,
            ThreeDError::PreparationLimitExceeded {
                resource: "fill pieces",
                limit,
                requested,
            } if limit == pieces - 1 && requested > limit
        ));
    }

    #[test]
    fn zero_retained_limits_allow_a_fully_clipped_vector() {
        let camera = camera();
        let points = path_points(
            &[
                [1_000.0, -1.0, 0.0],
                [1_002.0, -1.0, 0.0],
                [1_002.0, 1.0, 0.0],
                [1_000.0, 1.0, 0.0],
            ],
            true,
        );
        let plan = vector_plan(
            &points,
            [0.2, 0.4, 0.6, 1.0],
            [0.9, 0.3, 0.1, 1.0],
            2.0,
            camera.revision(),
            |_| {},
        );
        let draws = [ThreeDDraw::Vector(VectorDraw::new(&plan, 0))];
        let job = ThreeDJob::new_with_limits(
            &camera,
            &draws,
            Tiling::default(),
            ThreeDPreparationLimits {
                max_draws: 1,
                max_projected_curves: 0,
                max_fill_pieces: 0,
                max_raster_triangles: 0,
                max_working_bytes: u64::MAX,
            },
        )
        .expect("transient clip fragments do not consume retained-row limits");
        let vector = compiled_vector(&job);
        assert!(vector.curves.is_empty());
        assert!(vector.fill.is_empty());
    }

    #[test]
    fn three_d_worker_scratch_is_warmed_once_and_reused() {
        let camera = camera();
        let dot = TrueDotDraw::new([0.0; 3], 0.4, color("#FFFFFF", 1.0));
        let draws = [ThreeDDraw::TrueDot(dot)];
        let job = ThreeDJob::new(&camera, &draws, Tiling::default()).expect("prepared dot");

        let mut warm = FrameBuffer::new(job.layout().expect("layout"));
        job.render_into(4, &mut warm).expect("four-worker warmup");
        assert!(job.scratch_pool.heap_allocs() > 0);
        assert_eq!(job.scratch_pool.slots(), 4);
        let expected = warm.plane(0).to_vec();

        for threads in [4, 1] {
            let mut frame = FrameBuffer::new(job.layout().expect("layout"));
            job.render_into(threads, &mut frame).expect("steady render");
            assert_eq!(job.scratch_pool.heap_allocs(), 0);
            assert_eq!(job.scratch_pool.slots(), 4);
            assert_eq!(frame.plane(0), expected);
        }

        let mut grown = FrameBuffer::new(job.layout().expect("layout"));
        job.render_into(16, &mut grown).expect("larger-team warmup");
        assert!(job.scratch_pool.heap_allocs() > 0);
        assert_eq!(job.scratch_pool.slots(), 16);
        assert_eq!(grown.plane(0), expected);

        let mut steady = FrameBuffer::new(job.layout().expect("layout"));
        job.render_into(16, &mut steady)
            .expect("larger team is now steady");
        assert_eq!(job.scratch_pool.heap_allocs(), 0);
        assert_eq!(job.scratch_pool.slots(), 16);
        assert_eq!(steady.plane(0), expected);
    }

    #[test]
    fn owned_projection_rebinds_shared_rows_and_reuses_warm_scratch() {
        fn send_sync_owned<T: Send + Sync + 'static>(_: &T) {}
        fn assert_shared<T>(before: &ProjectedRows<T>, after: &ProjectedRows<T>) {
            let (ProjectedRows::Shared(before), ProjectedRows::Shared(after)) = (before, after)
            else {
                panic!("published projection rows must have shared ownership");
            };
            assert!(Arc::ptr_eq(before, after));
        }

        let camera = camera();
        let texture = Texture::from_rgba8(
            1,
            1,
            &[50, 80, 120, 255],
            crate::texture::TextureEncoding::Linear,
        )
        .unwrap();
        let mesh = full_triangle(-1.0, color("#FFFFFF", 0.2));
        let plan = vector_plan(
            &path_points(
                &[[-2.0, -1.0, 0.0], [0.0, 2.0, 0.0], [2.0, -1.0, 0.0]],
                true,
            ),
            [0.8, 0.1, 0.2, 0.8],
            [0.1, 0.8, 0.2, 1.0],
            2.0,
            camera.revision(),
            |_| {},
        );
        let dot = TrueDotDraw::new([1.5, 0.5, 0.5], 0.5, color("#FFFFFF", 0.8));
        let draws = [
            ThreeDDraw::Surface(SurfaceDraw::image(&mesh, &texture)),
            ThreeDDraw::Vector(VectorDraw::new(&plan, 0)),
            ThreeDDraw::Surface(SurfaceDraw::new(&mesh)),
            ThreeDDraw::TrueDot(dot),
        ];
        let job = ThreeDJob::new(&camera, &draws, Tiling::default()).unwrap();
        let expected = job.render(4).unwrap().as_bytes().to_vec();
        let projection = job.into_projection().unwrap();
        send_sync_owned(&projection);

        for threads in [4, 1, 16, 4] {
            let bound = projection.bind(&camera, &draws).unwrap();
            assert!(Arc::ptr_eq(&projection.scratch_pool, &bound.scratch_pool));
            for (original, rebound) in projection.draws.iter().zip(&bound.draws) {
                match (&original.primitive, &rebound.primitive) {
                    (
                        ProjectedPrimitive::Triangles {
                            triangles: before, ..
                        },
                        ProjectedPrimitive::Triangles {
                            triangles: after,
                            shader,
                        },
                    ) => {
                        assert_shared(before, after);
                        if let Shader::Texture { material, .. } = shader {
                            assert!(std::ptr::eq(material.light, &texture));
                        }
                    }
                    (ProjectedPrimitive::Vector(before), ProjectedPrimitive::Vector(after)) => {
                        assert_shared(&before.0, &after.0);
                    }
                    _ => panic!("binding preserves painter-ordered primitive kinds"),
                }
            }
            assert_eq!(bound.render(threads).unwrap().as_bytes(), expected);
            if threads != 16 {
                assert_eq!(projection.scratch_pool.heap_allocs(), 0);
            }
        }
        assert_eq!(projection.scratch_pool.slots(), 16);
        assert!(matches!(
            projection.bind(&camera, &draws[..3]),
            Err(ThreeDError::ProjectionMismatch)
        ));
        assert!(matches!(
            projection.bind(&camera, &[ThreeDDraw::TrueDot(dot); 4]),
            Err(ThreeDError::ProjectionMismatch)
        ));
        let mut moved_camera = camera.clone();
        moved_camera
            .frame_mut()
            .set_center([1.0, 0.0, 0.0])
            .unwrap();
        assert!(matches!(
            projection.bind(&moved_camera, &draws),
            Err(ThreeDError::ProjectionMismatch)
        ));
    }

    #[test]
    fn three_d_scratch_pool_refuses_an_unrepresentable_team_atomically() {
        let pool = TileScratchPool::new();
        assert_eq!(pool.prepare(1, 1, usize::MAX), Err(FrameError::TooLarge));
        assert_eq!(pool.slots(), 0);
        assert_eq!(pool.heap_allocs(), 0);
    }

    #[test]
    fn refused_3d_worker_start_leaves_destination_untouched() {
        let camera = camera();
        let dot = TrueDotDraw::new([0.0; 3], 0.4, color("#FFFFFF", 1.0));
        let draws = [ThreeDDraw::TrueDot(dot)];
        let job = ThreeDJob::new(&camera, &draws, Tiling::default()).expect("prepared dot");
        let mut destination = FrameBuffer::new(job.layout().expect("layout"));
        destination.plane_mut(0).fill(0xA5);
        let untouched = destination.plane(0).to_vec();
        let spawner = crate::engine::test_support::RefusingScopedSpawner::new(1);

        assert_eq!(
            job.render_into_with_spawner(4, &mut destination, &spawner),
            Err(FrameError::WorkerSpawnFailed {
                requested: 4,
                spawned: 1,
            })
        );
        assert_eq!(spawner.attempts(), 2);
        assert_eq!(destination.plane(0), untouched);
    }

    #[test]
    fn draw_and_working_byte_limits_are_checked_before_publication() {
        let camera = camera();
        let mut dot = TrueDotDraw::new([0.0; 3], 0.25, color("#FFFFFF", 1.0));
        dot.clip_planes[0] = [1.0, 0.0, 0.0, -1000.0];
        let draws = [ThreeDDraw::TrueDot(dot)];
        let draw_bytes =
            u64::try_from(std::mem::size_of::<CompiledDraw<'_>>()).expect("draw row size fits u64");
        let exact = ThreeDPreparationLimits {
            max_draws: 1,
            max_projected_curves: 0,
            max_fill_pieces: 0,
            max_raster_triangles: 0,
            max_working_bytes: draw_bytes,
        };
        let job = ThreeDJob::new_with_limits(&camera, &draws, Tiling::default(), exact)
            .expect("one clipped-empty draw fits its exact row bytes");
        assert_eq!(job.draw_count(), 1);
        assert_eq!(job.preparation_bytes(), draw_bytes);
        assert!(matches!(
            job.into_projection(),
            Err(ThreeDError::PreparationLimitExceeded {
                resource: "preparation working bytes",
                ..
            })
        ));

        let owned_bytes = draw_bytes
            + std::mem::size_of::<ProjectedDraw<()>>() as u64
            + std::mem::size_of::<(Vec<RasterTriangle>, [usize; 2])>() as u64;
        let projection = ThreeDJob::new_with_limits(
            &camera,
            &draws,
            Tiling::default(),
            ThreeDPreparationLimits {
                max_working_bytes: owned_bytes,
                ..exact
            },
        )
        .unwrap()
        .into_projection()
        .expect("owned draw rows and shared owner fit their exact admitted bytes");
        assert_eq!(projection.preparation_bytes, owned_bytes);
        assert_eq!(
            projection
                .bind(&camera, &draws)
                .unwrap()
                .preparation_bytes(),
            owned_bytes
        );

        assert!(matches!(
            ThreeDJob::new_with_limits(
                &camera,
                &draws,
                Tiling::default(),
                ThreeDPreparationLimits {
                    max_draws: 0,
                    ..exact
                },
            ),
            Err(ThreeDError::PreparationLimitExceeded {
                resource: "draw rows",
                limit: 0,
                requested: 1,
            })
        ));
        assert!(matches!(
            ThreeDJob::new_with_limits(
                &camera,
                &draws,
                Tiling::default(),
                ThreeDPreparationLimits {
                    max_working_bytes: draw_bytes - 1,
                    ..exact
                },
            ),
            Err(ThreeDError::PreparationLimitExceeded {
                resource: "preparation working bytes",
                limit,
                requested,
            }) if limit == draw_bytes - 1 && requested == draw_bytes
        ));
    }

    #[test]
    fn clipped_surface_amplification_obeys_the_triangle_budget() {
        let camera = camera();
        let white = color("#FFFFFF", 1.0);
        let mesh = SurfaceMesh::new(
            vec![
                vertex([-2.0, -1.0, 0.0], [0.0, 0.0, 1.0], white),
                vertex([2.0, -1.0, 0.0], [0.0, 0.0, 1.0], white),
                vertex([2.0, 1.0, 0.0], [0.0, 0.0, 1.0], white),
            ],
            vec![0, 1, 2],
        )
        .expect("one source triangle");
        let mut surface = SurfaceDraw::new(&mesh);
        surface.shading = [0.0; 3];
        surface.clip_planes[0] = [1.0, 0.0, 0.0, 0.0];
        let draws = [ThreeDDraw::Surface(surface)];
        let exact = ThreeDPreparationLimits {
            max_draws: 1,
            max_projected_curves: 0,
            max_fill_pieces: 0,
            max_raster_triangles: 2,
            max_working_bytes: u64::MAX,
        };
        let job = ThreeDJob::new_with_limits(&camera, &draws, Tiling::default(), exact)
            .expect("the clipped quad expands to exactly two triangles");
        assert!(matches!(
            &job.draws[0].primitive,
            CompiledPrimitive::Triangles { triangles, .. } if triangles.len() == 2
        ));

        assert!(matches!(
            ThreeDJob::new_with_limits(
                &camera,
                &draws,
                Tiling::default(),
                ThreeDPreparationLimits {
                    max_raster_triangles: 1,
                    ..exact
                },
            ),
            Err(ThreeDError::PreparationLimitExceeded {
                resource: "raster triangles",
                limit: 1,
                requested: 2,
            })
        ));
    }

    #[test]
    fn allocator_refusal_is_typed_and_leaves_the_budget_unpublished() {
        let limits = ThreeDPreparationLimits {
            max_draws: u64::MAX,
            max_projected_curves: u64::MAX,
            max_fill_pieces: u64::MAX,
            max_raster_triangles: u64::MAX,
            max_working_bytes: u64::MAX,
        };
        let mut budget = PreparationBudget::new(limits);
        let mut rows: Vec<u8> = Vec::new();
        let requested = usize::MAX;
        assert!(matches!(
            budget.reserve_rows(&mut rows, PreparationRows::Draws, requested),
            Err(ThreeDError::PreparationAllocationFailed {
                resource: "draw rows",
                requested: value,
            }) if value == u64::try_from(requested).unwrap_or(u64::MAX)
        ));
        assert!(rows.is_empty());
        assert_eq!(budget.draws, 0);
        assert_eq!(budget.working_bytes, 0);
    }

    #[test]
    fn oversized_scheduling_tiles_size_scratch_to_the_covered_rectangle() {
        let camera = Camera::new(crate::camera::CameraConfig {
            resolution: (1, 1),
            samples: 4,
            background: color("#204080", 1.0),
            ..crate::camera::CameraConfig::default()
        })
        .expect("tiny camera");
        let oversized = ThreeDJob::new(
            &camera,
            &[],
            Tiling {
                macro_tile: u32::MAX,
                fine_tile: u32::MAX,
            },
        )
        .expect("oversized scheduling tile");
        let ordinary = ThreeDJob::new(&camera, &[], Tiling::default()).expect("ordinary schedule");
        let expected = ordinary.render(1).expect("ordinary tiny frame");

        for threads in [1, 4] {
            let actual = oversized
                .render(threads)
                .expect("one covered pixel cannot inherit square tile scratch");
            assert_eq!(actual.layout(), expected.layout());
            assert_eq!(
                actual.plane(0),
                expected.plane(0),
                "scratch extent changed frame bytes at {threads} threads"
            );
        }
    }

    #[test]
    fn kept_lighting_formula_brightens_and_shadows_without_dark_shift() {
        let base = Srgb {
            r: 0.2,
            g: 0.2,
            b: 0.2,
        }
        .to_linear(0.75);
        let bright = finalize_color(
            base,
            [0.0; 3],
            [0.0, 0.0, 1.0],
            [0.3, 0.2, 0.4],
            [0.0, 0.0, 10.0],
            [0.0, 0.0, 10.0],
        );
        assert!((fmn_frame::transfer::srgb_encode(bright.r) - 0.6).abs() < 1e-12);
        assert_eq!(bright.a, 0.75);

        let shadow = finalize_color(
            base,
            [0.0; 3],
            [0.0, 0.0, 1.0],
            [0.3, 0.0, 0.4],
            [0.0, 0.0, -10.0],
            [0.0, 0.0, 10.0],
        );
        assert!((fmn_frame::transfer::srgb_encode(shadow.r) - 0.12).abs() < 1e-12);
        assert_eq!(DARK_SHIFT, 0.2);
    }

    #[test]
    fn depth_test_is_opt_in_inside_painter_order() {
        let camera = camera();
        let near = full_triangle(2.0, color("#0000FF", 1.0));
        let far = full_triangle(-2.0, color("#FF0000", 1.0));
        let overlay = full_triangle(0.0, color("#00FF00", 0.5));
        let mut near_draw = SurfaceDraw::new(&near);
        near_draw.shading = [0.0; 3];
        let mut far_draw = SurfaceDraw::new(&far);
        far_draw.shading = [0.0; 3];
        let mut overlay_draw = SurfaceDraw::new(&overlay);
        overlay_draw.shading = [0.0; 3];
        overlay_draw.depth_test = false;
        let draws = [
            ThreeDDraw::Surface(near_draw),
            ThreeDDraw::Surface(far_draw),
            ThreeDDraw::Surface(overlay_draw),
        ];
        let frame = ThreeDJob::new(&camera, &draws, Tiling::default())
            .expect("job")
            .render(1)
            .expect("frame");
        let center = pixel(&frame, 16, 12);
        assert!(center[1] > center[0], "painter overlay must remain on top");
        assert!(center[2] > center[0], "far red must fail against near blue");
    }

    fn canonical_xy_stroke_stage() -> (Stage, fmn_mobject::Mob) {
        let mut buffer = RecordBuffer::new(RecordSchema::vmobject(), 3).unwrap();
        buffer.write_range(
            "point",
            0,
            &[0.75, -0.25, 0.0, 0.75, 0.0, 0.0, 0.75, 0.25, 0.0],
        );
        buffer.write_range("stroke_rgba", 0, &[0.8, 0.9, 1.0, 1.0].repeat(3));
        buffer.write_range("stroke_width", 0, &[4.0; 3]);
        let mut stage = Stage::new();
        let mob = stage.add(Mobject::from_buffer(buffer));
        stage.add_to_scene(mob).unwrap();
        stage.apply_affine(
            mob,
            fmn_mobject::Placement::new(
                [[2.0, 0.0, 0.0], [0.0, 2.0, 0.0], [0.0, 0.0, 1.0]],
                [0.25, 0.0, 0.0],
            ),
        );
        (stage, mob)
    }

    #[test]
    fn canonical_xy_camera_strokes_use_affine_widths_without_mutating_authored_style() {
        let camera = Camera::new(crate::CameraConfig {
            resolution: (480, 854),
            ..crate::CameraConfig::default()
        })
        .unwrap();
        let (stage, mob) = canonical_xy_stroke_stage();
        let authored_uniforms = *stage.get(mob).unwrap().uniforms();
        assert!(!authored_uniforms.flat_stroke);
        let mut plan = RenderPlan::new();
        plan.sync(&stage, camera.revision()).unwrap();
        let instance = &plan.shapes().instances()[0];
        let authored_style = plan.styles().get(instance.style).unwrap().clone();
        let authored_segments = plan.segments().to_vec();
        let job = ThreeDJob::new(
            &camera,
            &[ThreeDDraw::Vector(VectorDraw::new(&plan, 0))],
            Tiling::default(),
        )
        .unwrap();
        let vector = compiled_vector(&job);
        let map = ScreenMap {
            scale: f64::from(camera.pixel_height()) / fmn_core::constants::FRAME_HEIGHT,
            origin: [240.0, 427.0],
            y_up: true,
        };
        let expected = crate::stroke::half_width_px(&authored_style, map, 0.5);
        assert!(
            expected > 2.0,
            "the portrait witness has a real stroke width"
        );
        let widths = projected_half_widths(
            &camera,
            &vector.style,
            vector.normal,
            vector.curves[0].world,
            0.5,
            0.5,
        );
        for width in widths {
            assert!(
                (width - expected).abs() < 1e-11,
                "off-axis canonical XY width {width} differs from affine width {expected}"
            );
        }
        let mut prepared_style = authored_style.clone();
        prepared_style.flat_stroke = true;
        assert_eq!(vector.style, prepared_style);
        assert_eq!(plan.styles().get(instance.style), Some(&authored_style));
        assert_eq!(plan.segments(), authored_segments);
        assert_eq!(*stage.get(mob).unwrap().uniforms(), authored_uniforms);
    }

    #[test]
    fn canonical_xy_camera_stroke_proof_preserves_real_camera_semantics() {
        for case in [
            "camera translation",
            "camera zoom",
            "camera rotation",
            "camera field of view",
            "camera width",
            "pixel reset",
            "depth",
            "shading",
            "user clip",
            "fixed frame",
            "zoom-scaled stroke",
            "off-plane control",
            "off-plane translation",
            "affine tilt",
        ] {
            let mut camera = Camera::new(crate::CameraConfig {
                resolution: (480, 854),
                ..crate::CameraConfig::default()
            })
            .unwrap();
            let (mut stage, mob) = canonical_xy_stroke_stage();
            match case {
                "camera translation" => {
                    camera.frame_mut().set_center([0.25, 0.0, 0.0]).unwrap();
                }
                "camera zoom" => {
                    camera.frame_mut().set_height(4.0).unwrap();
                }
                "camera rotation" => {
                    camera
                        .frame_mut()
                        .set_orientation([0.0, 0.0, 0.6, 0.8])
                        .unwrap();
                }
                "camera field of view" => {
                    camera.frame_mut().set_field_of_view(0.9).unwrap();
                }
                "camera width" => {
                    let width = camera.frame().width();
                    camera.frame_mut().set_width(width * 1.1).unwrap();
                }
                "pixel reset" => camera.set_pixel_shape(481, 854).unwrap(),
                "depth" => stage.uniforms_mut(mob).unwrap().depth_test = true,
                "shading" => stage.uniforms_mut(mob).unwrap().shading = [0.2, 0.0, 0.0],
                "user clip" => {
                    stage.uniforms_mut(mob).unwrap().clip_planes[0] = [1.0, 0.0, 0.0, -1.0];
                }
                "fixed frame" => stage.uniforms_mut(mob).unwrap().is_fixed_in_frame = 0.5,
                "zoom-scaled stroke" => {
                    stage.uniforms_mut(mob).unwrap().scale_stroke_with_zoom = true;
                }
                "off-plane control" => {
                    stage
                        .set_points(
                            mob,
                            &[[1.75, -0.5, 0.0], [1.75, 0.0, 0.25], [1.75, 0.5, 0.0]],
                        )
                        .unwrap();
                }
                "off-plane translation" => {
                    stage.shift(mob, [0.0, 0.0, 0.25]);
                }
                "affine tilt" => {
                    stage.apply_affine(
                        mob,
                        fmn_mobject::Placement::new(
                            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.25, 1.0]],
                            [0.0; 3],
                        ),
                    );
                }
                _ => unreachable!("the fixture names every exclusion"),
            }
            let mut plan = RenderPlan::new();
            plan.sync(&stage, camera.revision()).unwrap();
            let instance = &plan.shapes().instances()[0];
            let authored_style = plan.styles().get(instance.style).unwrap().clone();
            assert!(!authored_style.flat_stroke);
            let job = ThreeDJob::new(
                &camera,
                &[ThreeDDraw::Vector(VectorDraw::new(&plan, 0))],
                Tiling::default(),
            )
            .unwrap();
            assert_eq!(compiled_vector(&job).style, authored_style, "{case}");
            assert!(!stage.get(mob).unwrap().uniforms().flat_stroke, "{case}");
        }
    }

    #[test]
    fn tilted_flat_and_camera_facing_strokes_have_distinct_projected_widths() {
        let camera = camera();
        // The curve lies in the x-z plane and is almost x-tangent at its
        // midpoint. Its in-plane width direction is therefore almost pure
        // depth (strongly foreshortened), while the billboard direction is y.
        let world = [[-2.0, 0.0, -0.1], [0.0, 0.0, 1.0], [2.0, 0.0, 0.1]];
        let base = Style {
            stroke_width: 24.0,
            stroke_width_end: 24.0,
            ..Style::default()
        };
        let normal = unit_normal(world[0], world[1], world[2]);
        let billboard = projected_half_widths(&camera, &base, normal, world, 0.5, 0.5);
        let flat = projected_half_widths(
            &camera,
            &Style {
                flat_stroke: true,
                ..base
            },
            normal,
            world,
            0.5,
            0.5,
        );
        let billboard_mean = 0.5 * (billboard[0] + billboard[1]);
        let flat_mean = 0.5 * (flat[0] + flat[1]);
        assert!(
            (billboard_mean - flat_mean).abs() > 0.1,
            "tilted world-plane width must foreshorten: billboard={billboard:?}, flat={flat:?}"
        );
    }

    #[test]
    fn perspective_stroke_slabs_contain_adversarial_fragments_and_preserve_pixels() {
        let camera = Camera::new(crate::camera::CameraConfig {
            resolution: (80, 48),
            samples: 4,
            background: color("#05070A", 1.0),
            ..crate::camera::CameraConfig::default()
        })
        .expect("perspective corpus camera");
        let billboard = variable_stroke_vector_plan(
            &[[-2.7, -1.1, -0.4], [0.2, 1.8, 1.4], [2.4, -0.6, 0.3]],
            [0.2, 0.8, 1.0, 0.9],
            [6.0, 28.0],
            camera.revision(),
            |_| {},
        );
        let corner = path_points(
            &[[-2.4, -1.2, 0.7], [0.0, 1.4, 1.5], [2.3, -1.0, 0.1]],
            false,
        );
        let flat_miter = variable_stroke_vector_plan(
            &corner,
            [1.0, 0.35, 0.1, 0.85],
            [18.0, 42.0],
            camera.revision(),
            |uniforms| {
                uniforms.flat_stroke = true;
                uniforms.joint_type = JointType::Miter;
            },
        );
        let user_clipped = variable_stroke_vector_plan(
            &[[-3.0, 0.9, -0.5], [0.0, -1.8, 1.1], [3.0, 0.8, 0.4]],
            [0.55, 1.0, 0.25, 0.8],
            [12.0, 24.0],
            camera.revision(),
            |uniforms| uniforms.clip_planes[0] = [1.0, 0.0, 0.0, 0.0],
        );
        let draws = [
            ThreeDDraw::Vector(VectorDraw::new(&billboard, 0)),
            ThreeDDraw::Vector(VectorDraw::new(&flat_miter, 0)),
            ThreeDDraw::Vector(VectorDraw::new(&user_clipped, 0)),
        ];
        let bounded = ThreeDJob::new(&camera, &draws, Tiling::default())
            .expect("bounded perspective-vector corpus");
        assert_covered_stroke_samples_inside_bounds(&bounded);

        let one = bounded.render(1).expect("one-thread bounded frame");
        let four = bounded.render(4).expect("four-thread bounded frame");
        let sixteen = bounded.render(16).expect("sixteen-thread bounded frame");
        assert_eq!(one.as_bytes(), four.as_bytes());
        assert_eq!(one.as_bytes(), sixteen.as_bytes());

        let mut forced_full =
            ThreeDJob::new(&camera, &draws, Tiling::default()).expect("full-bound oracle job");
        for draw in &mut forced_full.draws {
            draw.bounds = Some([
                0.0,
                0.0,
                f64::from(camera.pixel_width()),
                f64::from(camera.pixel_height()),
            ]);
        }
        let forced = forced_full.render(1).expect("full-bound oracle frame");
        assert_eq!(
            one.as_bytes(),
            forced.as_bytes(),
            "work-elimination bounds changed the perspective vector corpus"
        );
        assert!(
            bounded.scheduled_tile_draw_count() < forced_full.scheduled_tile_draw_count(),
            "the adversarial corpus eliminated no draw/tile work"
        );
    }

    #[test]
    fn small_perspective_stroke_avoids_viewport_fanout_but_horizon_risk_falls_back() {
        let camera = Camera::new(crate::camera::CameraConfig {
            resolution: (320, 180),
            samples: 1,
            background: color("#000000", 1.0),
            ..crate::camera::CameraConfig::default()
        })
        .expect("fanout camera");
        let tiling = Tiling::default();
        let viewport_tiles = u64::from(camera.pixel_width().div_ceil(tiling.fine_tile.max(1)))
            * u64::from(camera.pixel_height().div_ceil(tiling.fine_tile.max(1)));

        let small = variable_stroke_vector_plan(
            &[[-0.7, -0.3, 0.2], [0.0, 0.45, 0.7], [0.8, -0.2, 0.4]],
            [1.0, 1.0, 1.0, 1.0],
            [6.0, 10.0],
            camera.revision(),
            |_| {},
        );
        let small_draws = [ThreeDDraw::Vector(VectorDraw::new(&small, 0))];
        let small_job = ThreeDJob::new(&camera, &small_draws, tiling).expect("small stroke job");
        assert!(
            small_job.scheduled_tile_draw_count() < viewport_tiles / 4,
            "small stroke still fans out to {} of {viewport_tiles} tiles",
            small_job.scheduled_tile_draw_count()
        );

        let near_z = 0.85 * camera.frame().focal_distance() / camera.frame().scale();
        let near = variable_stroke_vector_plan(
            &[
                [-0.2, -0.1, near_z],
                [0.0, 0.1, near_z],
                [0.2, -0.1, near_z],
            ],
            [1.0, 0.2, 0.2, 1.0],
            [400.0, 400.0],
            camera.revision(),
            |_| {},
        );
        let near_draws = [ThreeDDraw::Vector(VectorDraw::new(&near, 0))];
        let near_job = ThreeDJob::new(&camera, &near_draws, tiling).expect("near-plane stroke job");
        assert_eq!(
            near_job.scheduled_tile_draw_count(),
            viewport_tiles,
            "a slab that can meet the projection horizon must stay fail-closed"
        );
    }

    #[test]
    fn perspective_stroke_minimizes_signed_excess_before_choosing_a_curve() {
        let camera = camera();
        let origin = camera
            .project([0.0; 3], 1.0)
            .pixel(camera.pixel_shape())
            .expect("fixed origin");
        let x_basis = camera
            .project([1.0, 0.0, 0.0], 1.0)
            .pixel(camera.pixel_shape())
            .expect("fixed x basis");
        let y_basis = camera
            .project([0.0, 1.0, 0.0], 1.0)
            .pixel(camera.pixel_shape())
            .expect("fixed y basis");
        let world_at = |pixel: [f64; 2]| {
            [
                (pixel[0] - origin[0]) / (x_basis[0] - origin[0]),
                (pixel[1] - origin[1]) / (y_basis[1] - origin[1]),
                0.0,
            ]
        };
        let curve_at = |y: f64, s: f64| {
            let world = [world_at([4.0, y]), world_at([16.0, y]), world_at([28.0, y])];
            ProjectedCurvePiece {
                screen: Segment {
                    p0: [4.0, y, 0.0],
                    p1: [16.0, y, 0.0],
                    p2: [28.0, y, 0.0],
                    s0: s,
                    s1: s,
                },
                world,
            }
        };
        let vector = CompiledVector {
            fill: Vec::new(),
            curves: vec![curve_at(10.5, 0.0), curve_at(11.5, 1.0)],
            joins: Vec::new(),
            field: None,
            style: Style {
                stroke_width: 1.0,
                stroke_width_end: 400.0,
                anti_alias_width: 0.01,
                is_fixed_in_frame: 1.0,
                flat_stroke: true,
                scale_stroke_with_zoom: true,
                ..Style::default()
            },
            normal: [0.0, 0.0, 1.0],
            fill_plane: None,
            draws_fill: false,
            draws_stroke: true,
            bins: None,
        };
        let query = [16.0, 10.5];
        assert_eq!(
            vector_nearest(&camera, &vector, query)
                .expect("two curves")
                .s,
            0.0,
            "the narrow curve is geometrically nearest"
        );
        let (coverage, s, _, _) =
            vector_stroke_sample(&camera, &vector, query).expect("wide tube covers query");
        assert!(
            s > 0.99,
            "the farther wide curve must win distance-minus-width: s={s}"
        );
        assert!(coverage > 0.99);
    }

    #[test]
    fn binned_stroke_search_matches_the_full_scan_bit_for_bit() {
        let camera = camera();
        // A 3D helix: 59 curves at varying depth, so the per-curve reach is
        // perspective-dependent and the bins are built.
        let corners: Vec<Vec3> = (0..60)
            .map(|index| {
                let angle = f64::from(index) * 0.37;
                [
                    2.5 * angle.cos(),
                    1.8 * angle.sin(),
                    -1.5 + f64::from(index) / 20.0,
                ]
            })
            .collect();
        let points = path_points(&corners, false);
        let mut binned_samples = 0usize;
        let mut covered_samples = 0usize;
        for (joint_type, flat_stroke, width) in [
            (JointType::Auto, false, 20.0),
            (JointType::Auto, false, 100.0),
            (JointType::Miter, false, 100.0),
            (JointType::Bevel, false, 100.0),
            (JointType::Auto, true, 60.0),
        ] {
            let plan = vector_plan(
                &points,
                [0.0; 4],
                [1.0; 4],
                width,
                camera.revision(),
                |uniforms| {
                    uniforms.joint_type = joint_type;
                    uniforms.flat_stroke = flat_stroke;
                },
            );
            let job = ThreeDJob::new(
                &camera,
                &[ThreeDDraw::Vector(VectorDraw::new(&plan, 0))],
                Tiling::default(),
            )
            .expect("helix job");
            let binned = compiled_vector(&job);
            let bins = binned.bins.as_ref().expect("a 59-curve stroke is binned");
            let mut scanned = binned.clone();
            scanned.bins = None;
            // Callers treat coverage <= 0 as no stroke, so compare that view,
            // bit for bit.
            let observed = |sample: Option<(f64, f64, Vec3, f64)>| {
                sample
                    .filter(|(coverage, ..)| coverage.is_nan() || *coverage > 0.0)
                    .map(|(coverage, s, world, depth)| {
                        (
                            coverage.to_bits(),
                            s.to_bits(),
                            world.map(f64::to_bits),
                            depth.to_bits(),
                        )
                    })
            };
            for row in 0..80 {
                for column in 0..100 {
                    // Includes points outside the 32x24 viewport, which scan.
                    let point = [
                        -3.0 + f64::from(column) * 0.38,
                        -3.0 + f64::from(row) * 0.38,
                    ];
                    let expected = observed(vector_stroke_sample(&camera, &scanned, point));
                    assert_eq!(
                        observed(vector_stroke_sample(&camera, binned, point)),
                        expected,
                        "{joint_type:?} flat={flat_stroke} width={width} at {point:?}"
                    );
                    covered_samples += usize::from(expected.is_some());
                    binned_samples += usize::from(!matches!(
                        binned_stroke_nearest(&camera, binned, bins, point),
                        StrokeSearch::Scan
                    ));
                }
            }
        }
        assert!(
            covered_samples > 2_000,
            "the helix covers a real share: {covered_samples}"
        );
        assert!(
            binned_samples > 20_000,
            "most samples are decided by the bins: {binned_samples}"
        );
    }

    #[test]
    fn flat_straight_edges_use_the_whole_paths_unit_normal_and_fragment_depth() {
        let camera = camera();
        // z = x/2 + y/4. Every individual edge is straight, so deriving a
        // normal from one quadratic would choose an unrelated z-axis fallback;
        // the VMobject normal is the oriented area normal of the whole path.
        let tilted = path_points(
            &[
                [-2.0, -2.0, -1.5],
                [2.0, -2.0, 0.5],
                [2.0, 2.0, 1.5],
                [-2.0, 2.0, -0.5],
            ],
            true,
        );
        let plan = vector_plan(
            &tilted,
            [0.0; 4],
            [1.0; 4],
            100.0,
            camera.revision(),
            |uniforms| {
                uniforms.flat_stroke = true;
                uniforms.depth_test = true;
            },
        );
        let job = ThreeDJob::new(
            &camera,
            &[ThreeDDraw::Vector(VectorDraw::new(&plan, 0))],
            Tiling::default(),
        )
        .expect("tilted flat-stroke job");
        let vector = compiled_vector(&job);
        let expected = normalize([-8.0, -4.0, 16.0]).expect("nonzero plane normal");
        assert!(
            dot(vector.normal, expected) > 1.0 - 1e-12,
            "flat construction must use the path area normal: {:?}",
            vector.normal
        );
        let curve = &vector.curves[0];
        let per_curve_fallback = unit_normal(curve.world[0], curve.world[1], curve.world[2]);
        assert!(
            dot(vector.normal, per_curve_fallback) < 0.999,
            "fixture must distinguish the path normal from a straight-edge fallback"
        );

        let (center_world, step, _) =
            stroke_frame(&camera, &vector.style, vector.normal, curve.world, 0.5)
                .expect("nondegenerate stroke frame");
        let width = f64::from(
            vector.style.stroke_width
                + (vector.style.stroke_width_end - vector.style.stroke_width) * 0.5,
        );
        let query_world = add(
            center_world,
            mul(step, 0.5 * stroke_half_world(&camera, &vector.style, width)),
        );
        let query = camera
            .project(query_world, vector.style.is_fixed_in_frame)
            .pixel(camera.pixel_shape())
            .expect("offset stroke point is visible");
        let (coverage, _, sampled_world, sampled_depth) =
            vector_stroke_sample(&camera, vector, [query[0], query[1]])
                .expect("query lies inside the stroke");
        assert!(coverage > 0.5);
        let round_trip = camera
            .project(sampled_world, vector.style.is_fixed_in_frame)
            .pixel(camera.pixel_shape())
            .expect("sampled stroke fragment is visible");
        assert!((round_trip[0] - query[0]).abs() < 1e-10);
        assert!((round_trip[1] - query[1]).abs() < 1e-10);
        let center_depth = camera
            .project(center_world, vector.style.is_fixed_in_frame)
            .pixel(camera.pixel_shape())
            .expect("curve center is visible")[2];
        assert!(
            (sampled_depth - center_depth).abs() > 1e-6,
            "flat stroke depth must come from the offset fragment, not its curve center"
        );
    }

    #[test]
    fn vector_planarity_is_invariant_under_large_translation() {
        let translated = Segment {
            p0: [1.0e9, -1.0e9, 1.0e9],
            p1: [1.0e9 + 1.0, -1.0e9, 1.0e9],
            p2: [1.0e9 + 2.0, -1.0e9, 1.0e9 + 1.0e-5],
            s0: 0.0,
            s1: 1.0,
        };
        assert!(
            !vector_is_planar(&[translated], [0.0, 0.0, 1.0]),
            "world-space translation must not enlarge the local planarity tolerance"
        );
    }

    #[test]
    fn vector_planarity_admits_f32_quantized_dodecahedron_face() {
        let phi = (1.0 + 5.0_f64.sqrt()) / 2.0;
        let quantize = |value: f64| f64::from(value as f32);
        let vertices = [
            [quantize(phi), quantize(1.0 / phi), 0.0],
            [1.0, 1.0, 1.0],
            [quantize(1.0 / phi), 0.0, quantize(phi)],
            [1.0, -1.0, 1.0],
            [quantize(phi), quantize(-1.0 / phi), 0.0],
        ];
        let mut segments = std::array::from_fn::<_, 5, _>(|index| {
            let p0 = vertices[index];
            let p2 = vertices[(index + 1) % vertices.len()];
            Segment {
                p0,
                p1: mul(add(p0, p2), 0.5),
                p2,
                s0: index as f64 / vertices.len() as f64,
                s1: (index + 1) as f64 / vertices.len() as f64,
            }
        });
        let normal = shape_unit_normal(&segments, &[0]);
        let origin = segments[0].p0;
        let old_residual = segments
            .iter()
            .flat_map(|segment| [segment.p0, segment.p1, segment.p2])
            .map(|point| dot(normal, sub(point, origin)).abs())
            .fold(0.0f64, f64::max);
        assert!(
            old_residual > 1e-10,
            "fixture must exercise f32 quantization, residual={old_residual:e}"
        );
        assert!(
            vector_is_planar(&segments, normal),
            "f32-rounded points from one mathematical plane must be admitted"
        );

        segments[0].p1 = add(segments[0].p1, mul(normal, 1.0e-5));
        assert!(
            !vector_is_planar(&segments, normal),
            "geometric non-planarity above the quantization budget must still be refused"
        );
    }

    #[test]
    fn fill_and_stroke_depth_partition_as_distinct_fragments() {
        let camera = camera();
        let tilted = path_points(
            &[
                [-2.0, -2.0, -1.5],
                [2.0, -2.0, 0.5],
                [2.0, 2.0, 1.5],
                [-2.0, 2.0, -0.5],
            ],
            true,
        );
        let plan = vector_plan(
            &tilted,
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 1.0],
            200.0,
            camera.revision(),
            |uniforms| uniforms.depth_test = true,
        );
        let job = ThreeDJob::new(
            &camera,
            &[ThreeDDraw::Vector(VectorDraw::new(&plan, 0))],
            Tiling::default(),
        )
        .expect("tilted fill-and-stroke job");
        let vector = compiled_vector(&job);
        let (pixel, sample) = (0..camera.pixel_height())
            .flat_map(|y| (0..camera.pixel_width()).map(move |x| [x, y]))
            .find_map(|pixel| {
                let sample = shade_vector(&camera, vector, pixel, 1, [0, 0])?;
                let (fill, stroke) = (sample.fill?, sample.stroke?);
                ((fill.depth - stroke.depth).abs() > 1e-6).then_some((pixel, sample))
            })
            .expect("fixture must overlap fill and stroke at distinct depths");
        let fill = sample.fill.expect("candidate has fill");
        let stroke = sample.stroke.expect("candidate has stroke");
        let threshold = 0.5 * (fill.depth + stroke.depth);
        let nearer = if fill.depth < stroke.depth {
            fill
        } else {
            stroke
        };

        let background = color("#000000", 1.0);
        let mut scratch = TileScratch::<CertifiedScalar>::new(1, 1).expect("one-pixel scratch");
        scratch.clear(1, 1, background);
        scratch.depth[0] = threshold;
        scratch.raster_vector(
            &camera,
            vector,
            true,
            [pixel[0], pixel[1], pixel[0] + 1, pixel[1] + 1],
            1,
            1,
        );
        assert_eq!(
            scratch.color[0],
            source_over(nearer.source, background.premultiply()),
            "the farther internal pass must not hitchhike on the nearer pass's depth"
        );
    }

    #[test]
    fn four_by_four_vector_classifier_probes_the_raster_sample_lattice() {
        let camera = Camera::new(crate::camera::CameraConfig {
            resolution: (32, 24),
            samples: 4,
            background: color("#000000", 1.0),
            ..crate::camera::CameraConfig::default()
        })
        .expect("four-by-four camera");
        let screen_y_at = |world_y| {
            camera
                .project([0.0, world_y, 0.0], 1.0)
                .pixel(camera.pixel_shape())
                .expect("fixed-frame point is visible")[1]
        };
        let screen_zero = screen_y_at(0.0);
        let screen_one = screen_y_at(1.0);
        let target_y = 10.125;
        let world_y = (target_y - screen_zero) / (screen_one - screen_zero);
        let line = path_points(&[[-5.0, world_y, 0.0], [5.0, world_y, 0.0]], false);
        let plan = vector_plan(
            &line,
            [0.0; 4],
            [1.0; 4],
            1.0,
            camera.revision(),
            |uniforms| {
                uniforms.is_fixed_in_frame = 1.0;
                uniforms.flat_stroke = true;
                uniforms.scale_stroke_with_zoom = true;
                uniforms.anti_alias_width = 0.001;
            },
        );
        let job = ThreeDJob::new(
            &camera,
            &[ThreeDDraw::Vector(VectorDraw::new(&plan, 0))],
            Tiling::default(),
        )
        .expect("thin fixed-frame stroke");
        let vector = compiled_vector(&job);
        let coverage_at = |dx, dy| {
            vector_stroke_sample(&camera, vector, [16.0 + dx, 10.0 + dy])
                .map_or(0.0, |sample| sample.0)
        };
        assert_eq!(coverage_at(0.5, 0.5), 0.0);
        assert!(
            (0..3).all(|y| (0..3).all(|x| {
                coverage_at((f64::from(x) + 0.5) / 3.0, (f64::from(y) + 0.5) / 3.0) == 0.0
            })),
            "the former fixed three-by-three classifier must miss this edge"
        );
        assert!(
            (0..4).any(|y| (0..4).any(|x| {
                coverage_at((f64::from(x) + 0.5) / 4.0, (f64::from(y) + 0.5) / 4.0) > 0.0
            })),
            "the actual four-by-four raster lattice must observe this edge"
        );

        let mut scratch =
            TileScratch::<CertifiedScalar>::new(1, 4).expect("one-pixel supersample scratch");
        scratch.mark_vector_boundaries(&camera, vector, [16, 10, 17, 11], 1, 1);
        assert!(
            scratch.boundary[0],
            "the classifier must promote every pixel whose real sample lattice sees an edge"
        );
    }

    #[test]
    fn perspective_vectors_keep_bevel_and_miter_joint_overrides() {
        let camera = camera();
        let corner = path_points(
            &[[-2.5, -1.5, -0.5], [0.0, 0.0, 0.5], [2.0, -2.0, 1.0]],
            false,
        );
        let plan_for = |joint_type| {
            vector_plan(
                &corner,
                [0.0; 4],
                [1.0; 4],
                400.0,
                camera.revision(),
                |uniforms| uniforms.joint_type = joint_type,
            )
        };
        let bevel_plan = plan_for(JointType::Bevel);
        let miter_plan = plan_for(JointType::Miter);
        let bevel = ThreeDJob::new(
            &camera,
            &[ThreeDDraw::Vector(VectorDraw::new(&bevel_plan, 0))],
            Tiling::default(),
        )
        .expect("bevel job")
        .render(1)
        .expect("bevel frame");
        let miter = ThreeDJob::new(
            &camera,
            &[ThreeDDraw::Vector(VectorDraw::new(&miter_plan, 0))],
            Tiling::default(),
        )
        .expect("miter job")
        .render(1)
        .expect("miter frame");
        assert_ne!(
            sha256(bevel.as_bytes()),
            sha256(miter.as_bytes()),
            "perspective compilation must retain the joint override"
        );
    }

    #[test]
    fn retained_vectors_surfaces_and_true_dots_share_one_painter_sequence() {
        let camera = camera();
        let square = path_points(
            &[
                [-3.0, -3.0, 0.0],
                [3.0, -3.0, 0.0],
                [3.0, 3.0, 0.0],
                [-3.0, 3.0, 0.0],
            ],
            true,
        );
        let plan = vector_plan(
            &square,
            [0.0, 1.0, 0.0, 0.5],
            [0.0; 4],
            0.0,
            camera.revision(),
            |_| {},
        );
        let surface = full_triangle(-1.0, color("#FF0000", 1.0));
        let mut surface_draw = SurfaceDraw::new(&surface);
        surface_draw.shading = [0.0; 3];
        surface_draw.depth_test = false;
        let dot = TrueDotDraw::new([0.0, 0.0, 1.0], 3.0, color("#0000FF", 0.5));

        let ordered = [
            ThreeDDraw::Surface(surface_draw),
            ThreeDDraw::Vector(VectorDraw::new(&plan, 0)),
            ThreeDDraw::TrueDot(dot),
        ];
        let reordered = [
            ThreeDDraw::Vector(VectorDraw::new(&plan, 0)),
            ThreeDDraw::Surface(surface_draw),
            ThreeDDraw::TrueDot(dot),
        ];
        let a = ThreeDJob::new(&camera, &ordered, Tiling::default())
            .expect("mixed job")
            .render(1)
            .expect("frame");
        let b = ThreeDJob::new(&camera, &reordered, Tiling::default())
            .expect("mixed job")
            .render(1)
            .expect("frame");
        let a = pixel(&a, 16, 12);
        let b = pixel(&b, 16, 12);
        assert!(
            a[1] > b[1] + 0.15,
            "vector must remain above the first surface"
        );
        assert!(a[0] + 0.15 < b[0], "later surface must cover the vector");
        assert!(
            a[2] > 0.4 && b[2] > 0.4,
            "the final true dot stays above both: ordered={a:?}, reordered={b:?}"
        );
    }

    #[test]
    fn vector_depth_is_per_fragment_and_never_reorders_a_later_overlay() {
        let camera = camera();
        let square = path_points(
            &[
                [-3.0, -3.0, 2.0],
                [3.0, -3.0, 2.0],
                [3.0, 3.0, 2.0],
                [-3.0, 3.0, 2.0],
            ],
            true,
        );
        let plan = vector_plan(
            &square,
            [0.0, 0.0, 1.0, 1.0],
            [0.0; 4],
            0.0,
            camera.revision(),
            |uniforms| uniforms.depth_test = true,
        );
        let far = full_triangle(-2.0, color("#FF0000", 1.0));
        let mut far_draw = SurfaceDraw::new(&far);
        far_draw.shading = [0.0; 3];
        let overlay = TrueDotDraw::new([0.0, 0.0, 0.0], 3.0, color("#00FF00", 0.5));
        let draws = [
            ThreeDDraw::Vector(VectorDraw::new(&plan, 0)),
            ThreeDDraw::Surface(far_draw),
            ThreeDDraw::TrueDot(overlay),
        ];
        let frame = ThreeDJob::new(&camera, &draws, Tiling::default())
            .expect("mixed depth job")
            .render(1)
            .expect("frame");
        let center = pixel(&frame, 16, 12);
        assert!(
            center[0] < 0.05,
            "far red surface must fail the vector depth"
        );
        assert!(
            center[1] > 0.4,
            "non-depth overlay still composites later: {center:?}"
        );
        assert!(center[2] > 0.4, "near vector remains visible");
    }

    #[test]
    fn user_clip_plane_cuts_in_world_space() {
        let camera = camera();
        let mesh = full_triangle(0.0, color("#FFFFFF", 1.0));
        let mut draw = SurfaceDraw::new(&mesh);
        draw.shading = [0.0; 3];
        draw.depth_test = false;
        draw.clip_planes[0] = [1.0, 0.0, 0.0, 0.0];
        let draws = [ThreeDDraw::Surface(draw)];
        let frame = ThreeDJob::new(&camera, &draws, Tiling::default())
            .expect("job")
            .render(1)
            .expect("frame");
        assert!(pixel(&frame, 24, 12)[0] > 0.9);
        assert!(pixel(&frame, 8, 12)[0] < 0.01);
    }

    #[test]
    fn closed_fill_clipping_preserves_viewport_and_user_plane_corners() {
        let camera = camera();
        // Every original edge lies outside the viewport. Independent
        // per-curve clipping would therefore discard the whole path even
        // though its interior covers every pixel.
        let enclosing = path_points(
            &[
                [-20.0, -20.0, 0.0],
                [20.0, -20.0, 0.0],
                [20.0, 20.0, 0.0],
                [-20.0, 20.0, 0.0],
            ],
            true,
        );
        let plan = vector_plan(
            &enclosing,
            [1.0; 4],
            [0.0; 4],
            0.0,
            camera.revision(),
            |uniforms| {
                uniforms.clip_planes[0] = [1.0, 0.0, 0.0, 0.0];
                uniforms.clip_planes[1] = [0.0, 1.0, 0.0, 0.0];
            },
        );
        let frame = ThreeDJob::new(
            &camera,
            &[ThreeDDraw::Vector(VectorDraw::new(&plan, 0))],
            Tiling::default(),
        )
        .expect("clipped fill job")
        .render(1)
        .expect("frame");

        assert!(
            pixel(&frame, 24, 6)[0] > 0.99,
            "the positive x/y clip quadrant must remain filled"
        );
        assert!(
            pixel(&frame, 8, 6)[0] < 0.01,
            "the x user plane must remove the left quadrant"
        );
        assert!(
            pixel(&frame, 24, 18)[0] < 0.01,
            "the y user plane must remove the lower quadrant"
        );
    }

    #[test]
    fn user_plane_clips_the_stroke_surface_not_only_its_centerline() {
        let camera = camera();
        let line = path_points(&[[-3.0, 0.0, 0.0], [3.0, 0.0, 0.0]], false);
        let plan = vector_plan(
            &line,
            [0.0; 4],
            [1.0; 4],
            400.0,
            camera.revision(),
            |uniforms| uniforms.clip_planes[0] = [1.0, 0.0, 0.0, 0.0],
        );
        let frame = ThreeDJob::new(
            &camera,
            &[ThreeDDraw::Vector(VectorDraw::new(&plan, 0))],
            Tiling::default(),
        )
        .expect("clipped stroke job")
        .render(1)
        .expect("frame");
        assert!(
            pixel(&frame, 15, 12)[0] < 0.01,
            "the thick round cap must not bleed across x=0"
        );
        assert!(
            pixel(&frame, 17, 12)[0] > 0.9,
            "the retained side of the clipped stroke remains visible"
        );
    }

    #[test]
    fn camera_sides_keep_visible_strokes_with_offscreen_centerlines() {
        let camera = camera();
        for (corners, probe) in [
            ([[-5.5, -2.0, 0.0], [-5.5, 2.0, 0.0]], (0, 12)),
            ([[5.5, -2.0, 0.0], [5.5, 2.0, 0.0]], (31, 12)),
            ([[-2.0, 4.25, 0.0], [2.0, 4.25, 0.0]], (16, 0)),
            ([[-2.0, -4.25, 0.0], [2.0, -4.25, 0.0]], (16, 23)),
        ] {
            let line = path_points(&corners, false);
            let plan = vector_plan(
                &line,
                [0.0; 4],
                [1.0; 4],
                200.0,
                camera.revision(),
                |uniforms| {
                    uniforms.flat_stroke = true;
                    uniforms.anti_alias_width = 0.0;
                },
            );
            let draws = [ThreeDDraw::Vector(VectorDraw::new(&plan, 0))];
            let job = ThreeDJob::new(&camera, &draws, Tiling::default())
                .expect("offscreen-centerline stroke");
            let single = job.render(1).expect("single-thread frame");
            assert!(
                pixel(&single, probe.0, probe.1)[0] > 0.99,
                "visible stroke surface was clipped with its centerline: {corners:?}"
            );
            assert_eq!(
                single.as_bytes(),
                job.render(4).expect("four-thread frame").as_bytes(),
            );
        }
    }

    #[test]
    fn camera_side_clipping_keeps_caps_under_partial_fixed_frame_projection() {
        let mut camera = camera();
        camera
            .frame_mut()
            .set_orientation([1.0, 0.0, 0.0, 0.0])
            .expect("rotated camera");
        let line = path_points(&[[0.0, -9.25, 0.0], [0.0, -10.25, 0.0]], false);
        let plan = vector_plan(
            &line,
            [0.0; 4],
            [1.0; 4],
            200.0,
            camera.revision(),
            |uniforms| {
                uniforms.flat_stroke = true;
                uniforms.is_fixed_in_frame = 0.25;
                uniforms.scale_stroke_with_zoom = true;
                uniforms.anti_alias_width = 0.0;
            },
        );
        let draws = [ThreeDDraw::Vector(VectorDraw::new(&plan, 0))];
        let job = ThreeDJob::new(&camera, &draws, Tiling::default()).expect("mixed-frame stroke");
        let single = job.render(1).expect("single-thread frame");
        assert!(
            pixel(&single, 16, 0)[0] > 0.99,
            "anisotropic fixed-frame mixing clipped a visible round cap"
        );
        assert_eq!(
            single.as_bytes(),
            job.render(4).expect("four-thread frame").as_bytes(),
        );
    }

    #[test]
    fn clipping_does_not_reparameterize_a_planar_gradient() {
        let camera = camera();
        let tilted = path_points(
            &[
                [-5.0, -3.0, -0.5],
                [5.0, -3.0, 0.5],
                [5.0, 3.0, 0.5],
                [-5.0, 3.0, -0.5],
            ],
            true,
        );
        let plain = gradient_vector_plan(
            &tilted,
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
            camera.revision(),
            |_| {},
        );
        let clipped = gradient_vector_plan(
            &tilted,
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
            camera.revision(),
            |uniforms| uniforms.clip_planes[0] = [1.0, 0.0, 0.0, 0.0],
        );
        let render = |plan: &RenderPlan| {
            ThreeDJob::new(
                &camera,
                &[ThreeDDraw::Vector(VectorDraw::new(plan, 0))],
                Tiling::default(),
            )
            .expect("gradient job")
            .render(1)
            .expect("gradient frame")
        };
        let plain = pixel(&render(&plain), 22, 12);
        let clipped = pixel(&render(&clipped), 22, 12);
        assert!(
            plain[0] > 0.01 && plain[2] > 0.01,
            "fixture must exercise an interior ramp value: {plain:?}"
        );
        assert_eq!(
            clipped, plain,
            "a visibility plane cannot rewrite the object's color field"
        );
    }

    #[test]
    fn nonplanar_gradient_fill_is_a_named_refusal() {
        let camera = camera();
        let twisted = path_points(
            &[
                [-2.0, -2.0, 0.0],
                [2.0, -2.0, 0.0],
                [2.0, 2.0, 1.0],
                [-2.0, 2.0, 0.0],
            ],
            true,
        );
        let plan = gradient_vector_plan(
            &twisted,
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
            camera.revision(),
            |_| {},
        );
        assert_eq!(
            ThreeDJob::new(
                &camera,
                &[ThreeDDraw::Vector(VectorDraw::new(&plan, 0))],
                Tiling::default(),
            )
            .expect_err("a nonplanar MVC field has no silent 2D substitute"),
            ThreeDError::NonPlanarVectorGradient
        );
    }

    #[test]
    fn nonplanar_depth_fill_is_a_named_refusal() {
        let camera = camera();
        let twisted = path_points(
            &[
                [-2.0, -2.0, 0.0],
                [2.0, -2.0, 0.0],
                [2.0, 2.0, 1.0],
                [-2.0, 2.0, 0.0],
            ],
            true,
        );
        let plan = vector_plan(
            &twisted,
            [1.0; 4],
            [0.0; 4],
            0.0,
            camera.revision(),
            |uniforms| uniforms.depth_test = true,
        );
        assert_eq!(
            ThreeDJob::new(
                &camera,
                &[ThreeDDraw::Vector(VectorDraw::new(&plan, 0))],
                Tiling::default(),
            )
            .expect_err("a nonplanar fill has no single depth plane"),
            ThreeDError::NonPlanarVectorDepth
        );
    }

    #[test]
    fn nonplanar_shaded_fill_is_a_named_refusal() {
        let camera = camera();
        let twisted = path_points(
            &[
                [-2.0, -2.0, 0.0],
                [2.0, -2.0, 0.0],
                [2.0, 2.0, 1.0],
                [-2.0, 2.0, 0.0],
            ],
            true,
        );
        let plan = vector_plan(
            &twisted,
            [1.0; 4],
            [0.0; 4],
            0.0,
            camera.revision(),
            |uniforms| uniforms.shading = [0.3, 0.2, 0.1],
        );
        assert_eq!(
            ThreeDJob::new(
                &camera,
                &[ThreeDDraw::Vector(VectorDraw::new(&plan, 0))],
                Tiling::default(),
            )
            .expect_err("a nonplanar fill has no silent lighting surface"),
            ThreeDError::NonPlanarVectorShading
        );
    }

    /// Every row of a raster triangle, as bits.
    fn raster_bits(triangles: &[RasterTriangle]) -> Vec<u64> {
        let mut bits = Vec::new();
        for triangle in triangles {
            for vertex in &triangle.vertices {
                let a = vertex.attributes;
                bits.extend(
                    a.world
                        .iter()
                        .chain(&a.normal)
                        .chain(&a.color)
                        .chain(&a.uv)
                        .map(|v| v.to_bits()),
                );
                bits.push(a.opacity.to_bits());
                bits.extend(vertex.screen.iter().map(|v| v.to_bits()));
                bits.push(vertex.inverse_w.to_bits());
                bits.push(vertex.ndc_z.to_bits());
            }
            bits.extend(triangle.bounds.iter().map(|v| v.to_bits()));
        }
        bits
    }

    #[test]
    fn a_dot_faces_the_cameras_location_and_is_shaded_from_it() {
        // The job takes the camera's location once for all its dots. Each
        // dot's billboard must face that location and its shading must see
        // the dot from there, the values `Camera::location` gives, bit for
        // bit, for a camera turned and moved away from its light and the
        // origin; shaded dots and glow dots, on screen and off.
        let mut camera = camera();
        camera
            .frame_mut()
            .set_center([0.4, -0.3, 0.2])
            .expect("finite center");
        camera
            .frame_mut()
            .set_euler_angles(Some(0.7), Some(1.1), Some(-0.4))
            .expect("finite angles");
        camera
            .set_light_source_position([2.0, -5.0, 7.0])
            .expect("finite light");
        let location = camera.location();
        let light = camera.light_source_position();
        assert_ne!(location, light);
        let white = color("#ffffff", 1.0);
        let mut draws = Vec::new();
        for i in 0..12 {
            let t = f64::from(i);
            let center = [0.9 * t - 5.0, 0.6 * t - 3.0, 0.05 * t];
            let mut dot = TrueDotDraw::new(center, 0.2, white);
            dot.shading = [0.5, 0.3, 0.2];
            draws.push(ThreeDDraw::TrueDot(dot));
            draws.push(ThreeDDraw::TrueDot(TrueDotDraw::glow(center, 0.3, white)));
        }
        for center in [[400.0, 300.0, 0.0], [-400.0, 200.0, 1.0]] {
            let mut dot = TrueDotDraw::new(center, 0.2, white);
            dot.shading = [0.5, 0.3, 0.2];
            draws.push(ThreeDDraw::TrueDot(dot));
        }
        let job = ThreeDJob::new(&camera, &draws, Tiling::default()).expect("job");
        let (mut drawn, mut empty) = (0, 0);
        assert_eq!(job.draws.len(), draws.len());
        for (draw, compiled) in draws.iter().zip(&job.draws) {
            let ThreeDDraw::TrueDot(dot) = draw else {
                panic!("only dots were drawn")
            };
            let CompiledPrimitive::Triangles {
                triangles,
                shader:
                    Shader::Dot {
                        to_camera,
                        light_position,
                        camera_position,
                        ..
                    },
            } = &compiled.primitive
            else {
                panic!("a dot compiles to a dot")
            };
            assert_eq!(
                camera_position.map(f64::to_bits),
                location.map(f64::to_bits)
            );
            assert_eq!(light_position.map(f64::to_bits), light.map(f64::to_bits));
            let facing = normalize(sub(location, dot.center)).unwrap_or([0.0, 0.0, 1.0]);
            assert_eq!(to_camera.map(f64::to_bits), facing.map(f64::to_bits));
            if triangles.is_empty() {
                empty += 1;
            } else {
                drawn += 1;
            }
        }
        assert!(drawn > 0 && empty > 0, "drawn {drawn}, off screen {empty}");
    }

    /// The compile as it was before dots were compiled on threads, verbatim:
    /// the oracle for [`compile_draws`].
    fn sequential_compile<'a>(
        camera: &'a Camera,
        draws: &[ThreeDDraw<'a>],
        limits: ThreeDPreparationLimits,
    ) -> Result<(Vec<CompiledDraw<'a>>, PreparationBudget), ThreeDError> {
        let mut budget = PreparationBudget::new(limits);
        let mut compiled = Vec::new();
        budget.reserve_rows(&mut compiled, PreparationRows::Draws, draws.len())?;
        let projection = camera.projection();
        let location = camera.location();
        let mut clouds = Vec::new();
        for draw in draws {
            compiled.push(match *draw {
                ThreeDDraw::Vector(vector) => compile_vector(camera, vector, &mut budget)?,
                ThreeDDraw::Surface(surface) => {
                    compile_surface(camera, &projection, surface, &mut budget)?
                }
                ThreeDDraw::TrueDot(dot) => {
                    compile_dot(camera, &projection, location, dot, &mut budget)?
                }
                ThreeDDraw::DotCloud(cloud) => compile_cloud(cloud, &mut clouds, &mut budget)?,
            });
        }
        Ok((compiled, budget))
    }

    /// [`compile_draws`] as the job calls it.
    fn threaded_compile<'a>(
        camera: &'a Camera,
        draws: &[ThreeDDraw<'a>],
        limits: ThreeDPreparationLimits,
        threads: usize,
    ) -> Result<(Vec<CompiledDraw<'a>>, PreparationBudget), ThreeDError> {
        let mut budget = PreparationBudget::new(limits);
        let mut compiled = Vec::new();
        budget.reserve_rows(&mut compiled, PreparationRows::Draws, draws.len())?;
        compile_draws(
            camera,
            draws,
            &mut budget,
            &mut compiled,
            &mut Vec::new(),
            threads,
        )?;
        Ok((compiled, budget))
    }

    /// Compiled draws as comparable values: every row, bound and depth test
    /// as bits, every shader and vector as text.
    fn compiled_record(compiled: &[CompiledDraw<'_>]) -> (Vec<u64>, String) {
        use std::fmt::Write as _;
        let mut bits = Vec::new();
        let mut text = String::new();
        for draw in compiled {
            match &draw.primitive {
                CompiledPrimitive::Triangles { triangles, shader } => {
                    bits.push(triangles.len() as u64);
                    bits.extend(raster_bits(triangles));
                    write!(text, "{shader:?};").expect("write to a string");
                }
                vector => write!(text, "{vector:?};").expect("write to a string"),
            }
            bits.push(u64::from(draw.bounds.is_some()));
            bits.extend(draw.bounds.iter().flatten().map(|value| value.to_bits()));
            bits.push(u64::from(draw.depth_test));
        }
        (bits, text)
    }

    /// Check the blocks the dots of `draws` share and return how many there
    /// are. Each such dot's rows are a nonempty range of its block; a block's
    /// ranges follow one another in draw order from its first row to its
    /// last, leaving none out; and a block was reserved for at most
    /// [`DOT_BLOCK_ROWS`] rows, or grew for a dot that outgrew it.
    fn assert_dot_blocks(draws: &[CompiledDraw<'_>]) -> usize {
        let mut blocks = 0;
        let mut open: Option<(&Arc<Vec<RasterTriangle>>, u16)> = None;
        for draw in draws {
            let ProjectedPrimitive::Triangles {
                triangles: ProjectedRows::Block { rows, start, end },
                ..
            } = &draw.primitive
            else {
                continue;
            };
            assert!(start < end && *end as usize <= rows.len(), "{start}..{end}");
            match open {
                Some((block, last)) if Arc::ptr_eq(block, rows) => assert_eq!(*start, last),
                _ => {
                    if let Some((block, last)) = open {
                        assert_eq!(last as usize, block.len(), "rows left out");
                    }
                    assert_eq!(*start, 0);
                    assert!(
                        rows.capacity() <= DOT_BLOCK_ROWS.max(2 * rows.len()),
                        "{} rows reserved for {}",
                        rows.capacity(),
                        rows.len()
                    );
                    blocks += 1;
                }
            }
            open = Some((rows, *end));
        }
        if let Some((block, last)) = open {
            assert_eq!(last as usize, block.len(), "rows left out");
        }
        blocks
    }

    type CompileOutcome = Result<(Vec<u64>, String, String), String>;

    /// A compile's draws, its budget's every counter, or its error.
    fn compile_outcome(
        result: Result<(Vec<CompiledDraw<'_>>, PreparationBudget), ThreeDError>,
    ) -> CompileOutcome {
        result
            .map(|(compiled, budget)| {
                let (bits, text) = compiled_record(&compiled);
                (bits, text, format!("{budget:?}"))
            })
            .map_err(|error| format!("{error:?}"))
    }

    /// One random dot: on screen (`kind` below 0.6), far off it (below 0.8)
    /// or near the eye where the near plane cuts it; one in twenty of radius
    /// zero; some fixed in frame; with probability `cut`, cut by a user plane
    /// through it; and, if `rounded`, its corners cut off by all four planes,
    /// so that it is more than two rows.
    fn random_dot(
        unit: &mut impl FnMut() -> f64,
        eye: Vec3,
        kind: f64,
        cut: f64,
        rounded: bool,
    ) -> TrueDotDraw {
        let reach = (eye[0] * eye[0] + eye[1] * eye[1] + eye[2] * eye[2]).sqrt();
        let (center, radius) = if kind < 0.6 {
            (
                [14.0 * unit() - 7.0, 8.0 * unit() - 4.0, 2.0 * unit() - 1.0],
                0.02 + 0.3 * unit(),
            )
        } else if kind < 0.8 {
            (
                [
                    400.0 * unit() - 200.0,
                    400.0 * unit() - 200.0,
                    4.0 * unit() - 2.0,
                ],
                0.02 + 0.3 * unit(),
            )
        } else {
            let t = 0.01 + 0.2 * unit();
            let lateral = [8.0 * t * (unit() - 0.5), 5.0 * t * (unit() - 0.5), 0.0];
            (
                std::array::from_fn(|axis| eye[axis] * (1.0 - t) + lateral[axis]),
                t * reach * (0.2 + 2.0 * unit()),
            )
        };
        let radius = if unit() < 0.05 { 0.0 } else { radius };
        let tint = color(
            ["#E04070", "#40C0F0", "#F0E040"][(unit() * 3.0) as usize % 3],
            0.3 + 0.7 * unit(),
        );
        let mut dot = if unit() < 0.5 {
            TrueDotDraw::new(center, radius, tint)
        } else {
            TrueDotDraw::glow(center, radius, tint)
        };
        dot.shading = [unit(), unit(), unit()];
        dot.anti_alias_width = 1.5 * unit();
        dot.depth_test = unit() < 0.5;
        if unit() < 0.1 {
            dot.is_fixed_in_frame = unit();
        }
        if unit() < cut {
            let normal = [unit() - 0.5, unit() - 0.5, unit() - 0.5];
            let offset = radius * (unit() - 0.5);
            dot.clip_planes[(unit() * 4.0) as usize % 4] = [
                normal[0],
                normal[1],
                normal[2],
                offset - (normal[0] * center[0] + normal[1] * center[1] + normal[2] * center[2]),
            ];
        }
        if rounded {
            // Planes across the billboard, each keeping the center and lying
            // a little beyond the radius in some direction within it, where
            // the corners reach to the radius times the square root of two.
            let to_camera = normalize(sub(eye, center)).unwrap_or([0.0, 0.0, 1.0]);
            for plane in &mut dot.clip_planes {
                let across = cross(to_camera, [unit() - 0.5, unit() - 0.5, unit() - 0.5]);
                let toward = normalize(across).unwrap_or([1.0, 0.0, 0.0]);
                let reach = radius * (1.02 + 0.18 * unit());
                *plane = [
                    -toward[0],
                    -toward[1],
                    -toward[2],
                    reach + (toward[0] * center[0] + toward[1] * center[1] + toward[2] * center[2]),
                ];
            }
        }
        dot
    }

    #[test]
    fn dots_compiled_on_threads_are_the_sequential_compile_bit_for_bit() {
        // Long runs of dots are compiled ahead on worker threads and admitted
        // in painter order. Whatever the threads, the compile must be the
        // sequential one's: every row bit for bit, every shader, bound and
        // depth test, every counter of the budget, or the same error; and the
        // job built on it the same bins and accounting. Random scenes put
        // runs long and short (2047 and 2048 at the edge) between surfaces
        // and vectors, with dots on screen, off it, near the eye, cut by user
        // planes (in half the scenes most dots are, so a dot is often more
        // than two rows), fixed in frame and of radius zero; a non-finite or
        // invalid dot in three scenes of four; and limits ample, exactly
        // enough, running out somewhere, leaving too little for a round, and
        // the same for working bytes. Every round must hold no more rows
        // ahead than the limits still admitted when it started.
        let mut camera = camera();
        camera
            .frame_mut()
            .set_euler_angles(Some(0.3), Some(0.9), Some(-0.2))
            .expect("finite angles");
        let eye = camera.location();
        let mesh = full_triangle(-1.0, color("#336699", 1.0));
        let plan = vector_plan(
            &path_points(
                &[[-3.0, -1.5, 0.5], [0.0, 2.5, 0.5], [3.0, -1.5, 0.5]],
                true,
            ),
            [0.2, 0.7, 0.3, 0.5],
            [0.9, 0.7, 0.1, 0.8],
            1.6,
            camera.revision(),
            |_| {},
        );
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut unit = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        let row_bytes = std::mem::size_of::<RasterTriangle>() as u64;
        let (mut rounds, mut stopped, mut exhausted, mut many_rows) = (0, 0, 0, 0);
        let mut blocks = 0;
        let (mut passed, mut mixed, mut failed, mut limited) = (0, 0, 0, 0);
        for case in 0..8_usize {
            // A skewed scene's first run is rounded dots on screen, then dots
            // off it, and the rest of the scene is off it too: under limits
            // that hold exactly its rows, a round shares about two rows a
            // dot, and the workers of the rounded dots run out.
            let skewed = case % 4 == 0;
            let cut = if case % 2 == 1 { 0.7 } else { 0.1 };
            let mut draws = vec![if case % 4 < 2 {
                ThreeDDraw::Surface(SurfaceDraw::new(&mesh))
            } else {
                ThreeDDraw::Vector(VectorDraw::new(&plan, 0))
            }];
            let first_run = if skewed {
                4000
            } else {
                [2047, 2048, 2049 + (unit() * 3000.0) as usize][case % 3]
            };
            let mut longest = first_run;
            for index in 0..first_run {
                let place = unit();
                let dot = if !skewed {
                    random_dot(&mut unit, eye, place, cut, false)
                } else if index < first_run / 2 {
                    random_dot(&mut unit, eye, 0.3 * place, 0.0, true)
                } else {
                    random_dot(&mut unit, eye, 0.6 + 0.2 * place, 0.0, false)
                };
                draws.push(ThreeDDraw::TrueDot(dot));
            }
            draws.push(ThreeDDraw::Surface(SurfaceDraw::new(&mesh)));
            for (index, length) in [(unit() * 2600.0) as usize, (unit() * 300.0) as usize]
                .into_iter()
                .enumerate()
            {
                if index == 1 {
                    draws.push(ThreeDDraw::Vector(VectorDraw::new(&plan, 0)));
                }
                longest = longest.max(length);
                for _ in 0..length {
                    let place = unit();
                    let kind = if skewed { 0.6 + 0.2 * place } else { place };
                    draws.push(ThreeDDraw::TrueDot(random_dot(
                        &mut unit, eye, kind, cut, false,
                    )));
                }
            }
            // The clean scene's totals set the tight limits.
            let (clean, clean_budget) =
                sequential_compile(&camera, &draws, ThreeDPreparationLimits::default())
                    .expect("clean scene compiles");
            let total = clean_budget.raster_triangles;
            let before = clean_budget.raster_triangles
                - clean
                    .iter()
                    .skip(1)
                    .map(|draw| slot_triangles(draw) as u64)
                    .sum::<u64>();
            many_rows += clean.iter().filter(|draw| slot_triangles(draw) > 2).count();
            let bytes = clean_budget.working_bytes;
            drop(clean);
            // Every scene is compared clean, and three in four again with one
            // dot broken.
            let mut scenes = vec![draws.clone()];
            if case % 4 != 0 {
                let (at, mut bad) = loop {
                    let at = 1 + (unit() * (draws.len() - 2) as f64) as usize;
                    if let ThreeDDraw::TrueDot(dot) = draws[at] {
                        break (at, dot);
                    }
                };
                match case % 4 {
                    1 => bad.center[1] = f64::NAN,
                    2 => bad.radius = -0.5,
                    _ => bad.anti_alias_width = -1.0,
                }
                let mut broken = draws.clone();
                broken[at] = ThreeDDraw::TrueDot(bad);
                scenes.push(broken);
            }
            let ample = ThreeDPreparationLimits::default();
            let triangles = |max_raster_triangles| ThreeDPreparationLimits {
                max_raster_triangles,
                ..ample
            };
            let working = |max_working_bytes| ThreeDPreparationLimits {
                max_working_bytes,
                ..ample
            };
            let variants = [
                ample,
                triangles(total),
                triangles(before + (unit() * (total - before) as f64) as u64),
                triangles(before + 2 * PARALLEL_DOT_RUN as u64 - 1),
                working(bytes),
                working(bytes - (unit() * (total - before) as f64) as u64 * row_bytes),
            ];
            for (draws, limits) in scenes
                .iter()
                .flat_map(|draws| variants.map(|limits| (draws, limits)))
            {
                let oracle = compile_outcome(sequential_compile(&camera, draws, limits));
                if oracle.is_ok() {
                    passed += 1;
                    mixed += usize::from(!skewed);
                } else {
                    failed += 1;
                    limited += usize::from(
                        oracle
                            .as_ref()
                            .is_err_and(|error| error.contains("PreparationLimitExceeded")),
                    );
                }
                // What the first round must find admitted: the limits less
                // the draw slots and the first draw.
                let first_allowance = {
                    let mut budget = PreparationBudget::new(limits);
                    let mut compiled: Vec<CompiledDraw<'_>> = Vec::new();
                    budget
                        .reserve_rows(&mut compiled, PreparationRows::Draws, draws.len())
                        .expect("draw slots fit");
                    let projection = camera.projection();
                    compiled.push(
                        compile_draw(
                            &camera,
                            &projection,
                            eye,
                            draws[0],
                            &mut budget,
                            &mut Vec::new(),
                        )
                        .expect("the first draw fits"),
                    );
                    budget.remaining_rows::<RasterTriangle>(PreparationRows::RasterTriangles)
                };
                for threads in [1, 2, 3, 8] {
                    DOT_ROUNDS.with_borrow_mut(Vec::clear);
                    let result = threaded_compile(&camera, draws, limits, threads);
                    if let Ok((compiled, _)) = &result {
                        blocks += assert_dot_blocks(compiled);
                    }
                    let outcome = compile_outcome(result);
                    assert!(
                        outcome == oracle,
                        "case {case}, threads {threads}, limits {limits:?}: {:?} vs {:?}",
                        outcome
                            .as_ref()
                            .map(|(bits, _, budget)| (bits.len(), budget)),
                        oracle
                            .as_ref()
                            .map(|(bits, _, budget)| (bits.len(), budget)),
                    );
                    let records = DOT_ROUNDS.with_borrow_mut(std::mem::take);
                    if threads == 1 || longest < PARALLEL_DOT_RUN {
                        assert!(
                            records.is_empty(),
                            "case {case}, threads {threads}: {records:?}"
                        );
                    }
                    if first_run >= PARALLEL_DOT_RUN
                        && let Some(&(_, allowance, _, _)) = records.first()
                    {
                        assert_eq!(allowance, first_allowance, "case {case}");
                    }
                    for &(rows, allowance, ahead, size) in &records {
                        assert!(rows <= allowance, "case {case}: {records:?}");
                        assert!(ahead <= size && size <= allowance / 2, "case {case}");
                        rounds += 1;
                        if ahead < size {
                            stopped += 1;
                            if skewed && oracle.is_ok() {
                                exhausted += 1;
                            }
                        }
                    }
                }
                if limits == ample && oracle.is_ok() {
                    let threaded =
                        ThreeDJob::new_with_threads(&camera, draws, Tiling::default(), limits, 8)
                            .expect("threaded job");
                    let sequential =
                        ThreeDJob::new_with_limits(&camera, draws, Tiling::default(), limits)
                            .expect("sequential job");
                    assert_eq!(
                        compiled_record(&threaded.draws),
                        compiled_record(&sequential.draws)
                    );
                    // Dots a worker compiled share its blocks; they print,
                    // and are charged, as dots compiled one by one.
                    blocks += assert_dot_blocks(&threaded.draws);
                    assert_eq!(
                        format!("{:?}", threaded.draws),
                        format!("{:?}", sequential.draws)
                    );
                    assert_eq!(
                        projection_owner_bytes(&threaded.draws),
                        projection_owner_bytes(&sequential.draws)
                    );
                    assert_eq!(threaded.preparation_bytes(), sequential.preparation_bytes());
                    assert_eq!(
                        format!("{:?}", threaded.draw_bins),
                        format!("{:?}", sequential.draw_bins)
                    );
                    assert_eq!(
                        format!("{:?}", threaded.triangle_bins),
                        format!("{:?}", sequential.triangle_bins)
                    );
                    assert_eq!(threaded.sample_grid, sequential.sample_grid);
                    assert_eq!(
                        threaded
                            .into_projection()
                            .expect("threaded projection")
                            .preparation_bytes,
                        sequential
                            .into_projection()
                            .expect("sequential projection")
                            .preparation_bytes
                    );
                }
            }
        }
        assert!(
            rounds > 0 && stopped > 0 && exhausted > 0 && many_rows > 0 && blocks > 0,
            "rounds {rounds}, stopped {stopped}, share ran out {exhausted}, \
             dots of more than two rows {many_rows}, blocks {blocks}"
        );
        assert!(
            mixed > 0 && passed > mixed && failed > 0 && limited > 0,
            "passed {passed} ({mixed} not skewed), failed {failed}, over a limit {limited}"
        );
    }

    /// A wavy grid of `faces` triangles, quads of two (the last perhaps
    /// one), over x in -12..12 and y in -7..7, beyond the screen's edges,
    /// each vertex its own colour, normal and depth; with `toward_eye`, its
    /// right edge bent through the eye, so the near plane cuts its faces
    /// there and drops those behind it.
    fn random_grid(
        unit: &mut impl FnMut() -> f64,
        eye: Vec3,
        faces: usize,
        toward_eye: bool,
    ) -> SurfaceMesh {
        let columns = 64_usize;
        let rows = faces.div_ceil(2 * columns);
        let mut vertices = Vec::new();
        for row in 0..=rows {
            for column in 0..=columns {
                let across = column as f64 / columns as f64;
                let flat = [
                    24.0 * across - 12.0,
                    14.0 * row as f64 / rows as f64 - 7.0,
                    2.0 * unit() - 1.0,
                ];
                let bend = if toward_eye {
                    1.1 * across.powi(4)
                } else {
                    0.0
                };
                let point =
                    std::array::from_fn(|axis| flat[axis] * (1.0 - bend) + eye[axis] * bend);
                let tint = LinearRgba {
                    r: unit(),
                    g: unit(),
                    b: unit(),
                    a: 0.3 + 0.7 * unit(),
                };
                vertices.push(vertex(point, [unit() - 0.5, unit() - 0.5, 1.0], tint));
            }
        }
        let at = |row: usize, column: usize| {
            u32::try_from(row * (columns + 1) + column).expect("a vertex index")
        };
        let mut indices = Vec::new();
        for row in 0..rows {
            for column in 0..columns {
                indices.extend([at(row, column), at(row, column + 1), at(row + 1, column)]);
                indices.extend([
                    at(row + 1, column),
                    at(row, column + 1),
                    at(row + 1, column + 1),
                ]);
            }
        }
        indices.truncate(3 * faces);
        SurfaceMesh::new(vertices, indices).expect("mesh")
    }

    #[test]
    fn surface_faces_compiled_on_threads_are_the_sequential_compile_bit_for_bit() {
        // A surface with many faces has them compiled ahead on worker
        // threads and their rows admitted in painter order
        // (compile_faces_round). Whatever the threads, the compile must be
        // the sequential one's: every row bit for bit, every shader, bound
        // and depth test, every counter of the budget, or the same error;
        // and the job built on it the same bins and accounting. Random
        // grids, of faces just under and at PARALLEL_SURFACE_FACES and
        // more, half sorted to the camera, cross the screen's edges; two in
        // three bend through the eye, where the near plane cuts and drops
        // their faces, and one in three is cut by a user plane, so a face
        // makes no row, one or several. The limits are ample, exact, run out
        // in the calling thread's share, in a worker's and at the last row,
        // and the same for working bytes. Every round must hold no more rows
        // ahead than the limits still admitted when it started.
        let mut camera = camera();
        camera
            .frame_mut()
            .set_euler_angles(Some(0.3), Some(0.9), Some(-0.2))
            .expect("finite angles");
        let eye = camera.location();
        let lead = full_triangle(-1.0, color("#336699", 1.0));
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut unit = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        let row_bytes = std::mem::size_of::<RasterTriangle>() as u64;
        let (mut rounds, mut stopped, mut passed, mut failed) = (0, 0, 0, 0);
        let (mut culled, mut split) = (false, false);
        for case in 0..6_usize {
            let faces = [
                PARALLEL_SURFACE_FACES - 1,
                PARALLEL_SURFACE_FACES,
                9_000,
                20_000,
                12_345,
                7_001,
            ][case];
            let mut mesh = random_grid(&mut unit, eye, faces, case % 3 != 0);
            if case % 2 == 0 {
                mesh = mesh.always_sort_to_camera();
            }
            let mut surface = SurfaceDraw::new(&mesh);
            surface.shading = [unit(), unit(), unit()];
            if case % 3 == 1 {
                surface.clip_planes[1] = [0.3, -1.0, 0.2, 1.5];
            }
            let draws = [
                ThreeDDraw::Surface(SurfaceDraw::new(&lead)),
                ThreeDDraw::Surface(surface),
            ];
            let ample = ThreeDPreparationLimits::default();
            let (clean, clean_budget) =
                sequential_compile(&camera, &draws, ample).expect("clean grid compiles");
            let total = clean_budget.raster_triangles;
            let before = slot_triangles(&clean[0]) as u64;
            let rows = total - before;
            culled |= rows < faces as u64;
            // A face the clipper cuts can make several rows.
            let projection = camera.projection();
            split |= mesh.indices.as_chunks::<3>().0.iter().any(|face| {
                let world = face.map(|vertex| WorldVertex {
                    attributes: Attributes {
                        world: mesh.vertices[vertex as usize].point,
                        normal: [0.0, 0.0, 1.0],
                        color: [0.0; 4],
                        uv: [0.0; 2],
                        opacity: 1.0,
                    },
                });
                matches!(
                    unclipped(&projection, &world, 0.0, surface.clip_planes),
                    Err(Clipper::Needed)
                )
            });
            let bytes = clean_budget.working_bytes;
            drop(clean);
            let triangles = |max_raster_triangles| ThreeDPreparationLimits {
                max_raster_triangles,
                ..ample
            };
            let working = |max_working_bytes| ThreeDPreparationLimits {
                max_working_bytes,
                ..ample
            };
            let variants = [
                ample,
                triangles(total),
                triangles(before + rows / 20),
                triangles(before + rows / 2),
                triangles(total - 1),
                working(bytes),
                working(bytes - rows / 3 * row_bytes),
            ];
            for limits in variants {
                let oracle = compile_outcome(sequential_compile(&camera, &draws, limits));
                if oracle.is_ok() {
                    passed += 1;
                } else {
                    failed += 1;
                }
                for threads in [2, 3, 8, 64] {
                    FACE_ROUNDS.with_borrow_mut(Vec::clear);
                    let outcome =
                        compile_outcome(threaded_compile(&camera, &draws, limits, threads));
                    assert!(
                        outcome == oracle,
                        "case {case}, threads {threads}, limits {limits:?}: {:?} vs {:?}",
                        outcome
                            .as_ref()
                            .map(|(bits, _, budget)| (bits.len(), budget)),
                        oracle
                            .as_ref()
                            .map(|(bits, _, budget)| (bits.len(), budget)),
                    );
                    let records = FACE_ROUNDS.with_borrow_mut(std::mem::take);
                    if faces < PARALLEL_SURFACE_FACES {
                        assert!(records.is_empty(), "case {case}: {records:?}");
                    }
                    for &(allowance, ahead, complete) in &records {
                        assert!(ahead <= allowance, "case {case}: {records:?}");
                        rounds += 1;
                        stopped += usize::from(!complete);
                    }
                }
                if limits == ample {
                    let threaded =
                        ThreeDJob::new_with_threads(&camera, &draws, Tiling::default(), limits, 8)
                            .expect("threaded job");
                    let sequential =
                        ThreeDJob::new_with_limits(&camera, &draws, Tiling::default(), limits)
                            .expect("sequential job");
                    assert_eq!(
                        compiled_record(&threaded.draws),
                        compiled_record(&sequential.draws)
                    );
                    assert_eq!(threaded.preparation_bytes(), sequential.preparation_bytes());
                    assert_eq!(
                        format!("{:?}", threaded.triangle_bins),
                        format!("{:?}", sequential.triangle_bins)
                    );
                }
            }
        }
        assert!(
            rounds > 0 && stopped > 0 && culled && split,
            "rounds {rounds}, stopped {stopped}, faces culled {culled}, split {split}"
        );
        assert!(passed > 0 && failed > 0, "passed {passed}, failed {failed}");
    }

    #[test]
    fn worker_shares_never_sum_past_the_allowance() {
        // Shares are in proportion and rounded down, so a round's shares sum
        // to at most its allowance; and while the allowance holds two rows
        // for each of the round's dots, each share holds two for each of its
        // worker's, so a run of plain billboards never runs a share out.
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut unit = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        for case in 0..20_000_usize {
            let count = 1 + (unit() * 20_000.0) as usize;
            let workers = (1 + (unit() * MAX_DOT_WORKERS as f64) as usize).min(count);
            let allowance = match case % 4 {
                0 => 2 * count + (unit() * 1000.0) as usize,
                1 => 2 * count,
                2 => (unit() * 3.0 * count as f64) as usize,
                _ => usize::MAX - (unit() * 1000.0) as usize,
            };
            let per_worker = count.div_ceil(workers);
            let mut sum = 0_u128;
            let mut start = 0;
            while start < count {
                let dots = per_worker.min(count - start);
                let share = allowance_share(allowance, dots, count);
                if allowance >= 2 * count {
                    assert!(share >= 2 * dots, "case {case}");
                }
                sum += share as u128;
                start += dots;
            }
            assert!(sum <= allowance as u128, "case {case}");
        }
    }

    #[test]
    fn a_dot_billboard_appends_its_triangles_as_the_clipper_appends_each() {
        // Random dots from well inside the view to far outside and behind
        // the camera, one in five near the eye, with and without user planes
        // (one in seven through the dot's center), fixed in frame or not, a
        // few with a non-finite center, and budgets of no rows and of one
        // row as well as the default. The billboard's two triangles from
        // corners projected once must equal the two appended one after the
        // other bit for bit, result for result and budget for budget, and
        // every path must be exercised.
        let camera = camera();
        let projection = camera.projection();
        let eye = camera.location();
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut unit = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        let none = [[0.0; 4]; 4];
        let mut one = none;
        one[0] = [1.0, 0.0, 0.0, 0.0];
        let mut two = none;
        two[1] = [0.3, -0.7, 0.2, 1.5];
        two[3] = [0.0, 1.0, 0.0, 2.0];
        let (mut both, mut partly, mut rejected, mut general, mut refused) = (0, 0, 0, 0, 0);
        for case in 0..60_000_usize {
            let scale = [0.5, 3.0, 9.0, 40.0][case % 4];
            let mut center: [f64; 3] = if case % 5 == 4 {
                let t = 0.02 + 0.2 * unit();
                let lateral = [8.0 * t * (unit() - 0.5), 5.0 * t * (unit() - 0.5), 0.0];
                std::array::from_fn(|axis| eye[axis] * (1.0 - t) + lateral[axis])
            } else {
                std::array::from_fn(|_| (unit() - 0.5) * scale)
            };
            match case % 97 {
                0 => center[2] = f64::NAN,
                1 => center[1] = f64::INFINITY,
                _ => {}
            }
            let radius = [0.01, 0.1, 0.6, 2.5][(case / 4) % 4] * (0.25 + unit());
            let mut planes = [none, one, two][case % 3];
            if case % 7 == 0 {
                let normal = [unit() - 0.5, unit() - 0.5, unit() - 0.5];
                planes[2] = [
                    normal[0],
                    normal[1],
                    normal[2],
                    -(normal[0] * center[0] + normal[1] * center[1] + normal[2] * center[2]),
                ];
            }
            let fixed = if case % 11 == 0 { 1.0 } else { 0.0 };
            let limits = ThreeDPreparationLimits {
                max_raster_triangles: match case % 13 {
                    0 => 0,
                    1 => 1,
                    _ => ThreeDPreparationLimits::default().max_raster_triangles,
                },
                ..ThreeDPreparationLimits::default()
            };
            let [to_camera, right, up] = dot_billboard_axes(eye, center, radius);
            let color = [unit(), unit(), unit(), 1.0];
            let corner = |i: f64, j: f64| WorldVertex {
                attributes: Attributes {
                    world: add(center, add(mul(right, i), mul(up, j))),
                    normal: to_camera,
                    color,
                    uv: [i, j],
                    opacity: 1.0,
                },
            };
            let corners = [
                corner(-1.0, -1.0),
                corner(-1.0, 1.0),
                corner(1.0, -1.0),
                corner(1.0, 1.0),
            ];
            let mut quad = Vec::new();
            let mut quad_budget = PreparationBudget::new(limits);
            let quad_result = append_dot_billboard(
                &camera,
                &projection,
                &corners,
                fixed,
                planes,
                &mut quad,
                &mut quad_budget,
            );
            let mut each = Vec::new();
            let mut each_budget = PreparationBudget::new(limits);
            let each_result = [[0, 1, 2], [2, 1, 3]].into_iter().try_for_each(|indices| {
                append_clipped_triangle(
                    &camera,
                    &projection,
                    &indices.map(|index| corners[index]),
                    fixed,
                    planes,
                    &mut each,
                    &mut each_budget,
                )
            });
            assert_eq!(
                format!("{quad_result:?}"),
                format!("{each_result:?}"),
                "case {case}"
            );
            assert_eq!(raster_bits(&quad), raster_bits(&each), "case {case}");
            assert_eq!(
                quad_budget.rows(PreparationRows::RasterTriangles),
                each_budget.rows(PreparationRows::RasterTriangles),
                "case {case}"
            );
            let paths = [[0, 1, 2], [2, 1, 3]].map(|indices| {
                unclipped(
                    &projection,
                    &indices.map(|index| corners[index]),
                    fixed,
                    planes,
                )
            });
            // The triangles share an edge, so one cannot be unclipped while
            // the other is wholly outside a plane.
            match paths {
                [Ok(_), Ok(_)] => both += 1,
                [Err(Clipper::Empty), Err(Clipper::Empty)] => rejected += 1,
                [Ok(_), Err(Clipper::Needed)] | [Err(Clipper::Needed), Ok(_)] => partly += 1,
                [Ok(_), Err(Clipper::Empty)] | [Err(Clipper::Empty), Ok(_)] => {
                    panic!("case {case}: a shared edge both kept and rejected")
                }
                _ => general += 1,
            }
            if each_result.is_err() && each.len() == 1 {
                refused += 1;
            }
        }
        assert!(both > 5_000, "both triangles unclipped {both} times");
        assert!(partly > 100, "one unclipped and one clipped {partly} times");
        assert!(rejected > 3_000, "both rejected {rejected} times");
        assert!(general > 5_000, "the clipper needed {general} times");
        assert!(
            refused > 200,
            "refused at the second triangle {refused} times"
        );
    }

    #[test]
    fn unclipped_triangles_skip_the_clipper_with_its_exact_output() {
        // Random triangles from well inside the view to far outside and
        // behind the camera, with and without user planes, a few vertices
        // exactly on a user plane, and non-finite coordinates; and, one case
        // in five, triangles near the eye that cross only the near plane
        // (`z + w`, which binds only there). The fast path must equal the
        // general clipper bit for bit, result for result, and budget for
        // budget, and every path must be exercised.
        let camera = camera();
        let projection = camera.projection();
        let eye = camera.location();
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut unit = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        let none = [[0.0; 4]; 4];
        let mut one = none;
        one[0] = [1.0, 0.0, 0.0, 0.0];
        let mut two = none;
        two[1] = [0.3, -0.7, 0.2, 1.5];
        two[3] = [0.0, 1.0, 0.0, 2.0];
        let plane_sets = [none, one, two];
        let (mut fast, mut rejected, mut general, mut empty, mut split, mut near) =
            (0, 0, 0, 0, 0, 0);
        for case in 0..60_000_usize {
            let scale = [0.5, 3.0, 9.0, 40.0][case % 4];
            let center: [f64; 3] = std::array::from_fn(|_| (unit() - 0.5) * scale);
            let mut corners: [[f64; 3]; 3] = if case % 5 == 4 {
                std::array::from_fn(|_| {
                    let t = 0.02 + 0.2 * unit();
                    let lateral = [8.0 * t * (unit() - 0.5), 5.0 * t * (unit() - 0.5), 0.0];
                    std::array::from_fn(|axis| eye[axis] * (1.0 - t) + lateral[axis])
                })
            } else {
                std::array::from_fn(|_| {
                    std::array::from_fn(|axis| center[axis] + (unit() - 0.5) * scale * 0.5)
                })
            };
            match case % 97 {
                0 => corners[1][0] = 0.0,
                1 => corners[2][0] = -0.0,
                2 => corners[0][2] = f64::NAN,
                3 => corners[1][1] = f64::INFINITY,
                _ => {}
            }
            let triangle = corners.map(|world| WorldVertex {
                attributes: Attributes {
                    world,
                    normal: [unit(), unit(), 1.0],
                    color: [unit(), unit(), unit(), 1.0],
                    uv: [unit(), unit()],
                    opacity: unit(),
                },
            });
            let planes = plane_sets[case % 3];
            let fixed = if case % 11 == 0 { 1.0 } else { 0.0 };
            let mut quick = Vec::new();
            let mut quick_budget = PreparationBudget::new(ThreeDPreparationLimits::default());
            let quick_result = append_clipped_triangle(
                &camera,
                &projection,
                &triangle,
                fixed,
                planes,
                &mut quick,
                &mut quick_budget,
            );
            let mut slow = Vec::new();
            let mut slow_budget = PreparationBudget::new(ThreeDPreparationLimits::default());
            let slow_result = append_clipped_polygon(
                &camera,
                &projection,
                &triangle,
                fixed,
                planes,
                &mut slow,
                &mut slow_budget,
            );
            assert_eq!(
                format!("{quick_result:?}"),
                format!("{slow_result:?}"),
                "case {case}"
            );
            assert_eq!(raster_bits(&quick), raster_bits(&slow), "case {case}");
            assert_eq!(
                quick_budget.rows(PreparationRows::RasterTriangles),
                slow_budget.rows(PreparationRows::RasterTriangles),
                "case {case}"
            );
            let clips = triangle.map(|vertex| camera.project(vertex.attributes.world, fixed).clip);
            if planes == none
                && clips
                    .iter()
                    .all(|&[x, y, _, w]| [x + w, w - x, y + w, w - y].into_iter().all(inside))
                && clips.iter().any(|&[_, _, z, w]| !inside(z + w))
            {
                near += 1;
            }
            match unclipped(&projection, &triangle, fixed, planes) {
                Ok(_) => fast += 1,
                Err(Clipper::Empty) => {
                    assert!(
                        slow.is_empty(),
                        "case {case}: a rejected triangle the clipper keeps"
                    );
                    rejected += 1;
                }
                Err(Clipper::Needed) => {
                    general += 1;
                    match slow.len() {
                        0 => empty += 1,
                        1 => {}
                        _ => split += 1,
                    }
                }
            }
        }
        assert!(fast > 5_000, "fast path taken {fast} times");
        assert!(
            rejected > 1_000,
            "rejected without the clipper {rejected} times"
        );
        assert!(general > 5_000, "general path taken {general} times");
        assert!(empty > 1_000, "clipped away {empty} times");
        assert!(
            split > 1_000,
            "clipped into several triangles {split} times"
        );
        assert!(near > 1_000, "crossed only the near plane {near} times");
    }

    #[test]
    fn homogeneous_clipper_decides_as_the_clipping_passes_on_the_planes() {
        // Random world triangles almost never put a corner exactly on a clip
        // plane. These clip-space corners are exact multiples of w, so many
        // do (at +0 and -0), with w zero and negative, NaN and infinities.
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut pick = move |count: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % count).expect("a small index")
        };
        let attributes = Attributes {
            world: [0.0; 3],
            normal: [0.0, 0.0, 1.0],
            color: [1.0; 4],
            uv: [0.0; 2],
            opacity: 1.0,
        };
        let multiples = [-1.5, -1.0, -0.5, -0.0, 0.0, 0.5, 1.0, 1.5];
        let (mut kept, mut kept_flat_on_a_plane, mut empty, mut needed) = (0, 0, 0, 0);
        for case in 0..60_000 {
            let w = [1.0, 2.0, 0.75, 0.0, -1.0][pick(5)];
            let projected: [ProjectedVertex; 3] = std::array::from_fn(|_| {
                let mut clip = [0.0, 0.0, 0.0, w];
                for coordinate in &mut clip[..3] {
                    *coordinate = multiples[pick(8)] * w;
                }
                match pick(40) {
                    0 => clip[pick(4)] = f64::NAN,
                    1 => clip[pick(3)] = f64::INFINITY,
                    _ => {}
                }
                ProjectedVertex { clip, attributes }
            });
            let mut polygon = [projected[0]; 13];
            polygon[..3].copy_from_slice(&projected);
            let mut polygon_len = 3;
            for plane in 0..6 {
                (polygon, polygon_len) =
                    clip_projected_polygon(&polygon[..polygon_len], |vertex| {
                        homogeneous_distance(vertex.clip, plane)
                    })
                    .expect("clips");
                if polygon_len < 3 {
                    break;
                }
            }
            match homogeneous_clipper(projected.map(|vertex| vertex.clip)) {
                Ok(()) => {
                    assert_eq!(polygon_len, 3, "case {case}: kept, but clipped");
                    for (clipped, vertex) in polygon[..3].iter().zip(&projected) {
                        assert_eq!(
                            clipped.clip.map(f64::to_bits),
                            vertex.clip.map(f64::to_bits),
                            "case {case}: kept, but moved"
                        );
                    }
                    kept += 1;
                    if w > 0.0
                        && (0..6).any(|plane| {
                            projected
                                .iter()
                                .all(|vertex| homogeneous_distance(vertex.clip, plane) == 0.0)
                        })
                    {
                        kept_flat_on_a_plane += 1;
                    }
                }
                Err(Clipper::Empty) => {
                    assert!(
                        polygon_len < 3,
                        "case {case}: rejected, but clipped to {polygon_len}"
                    );
                    empty += 1;
                }
                Err(Clipper::Needed) => needed += 1,
            }
        }
        assert!(kept > 1_000, "kept {kept} times");
        assert!(
            kept_flat_on_a_plane > 20,
            "kept lying on a plane, w > 0, {kept_flat_on_a_plane} times"
        );
        assert!(empty > 1_000, "rejected {empty} times");
        assert!(needed > 1_000, "left to the clipper {needed} times");
    }

    #[test]
    fn homogeneous_clip_volume_rejects_geometry_behind_the_camera() {
        let camera = camera();
        let mesh = full_triangle(20.0, color("#FFFFFF", 1.0));
        let mut draw = SurfaceDraw::new(&mesh);
        draw.shading = [0.0; 3];
        draw.depth_test = false;
        let draws = [ThreeDDraw::Surface(draw)];
        let job = ThreeDJob::new(&camera, &draws, Tiling::default()).expect("job");
        assert_eq!(
            job.draw_count(),
            1,
            "clipped-empty draws retain painter order"
        );
        let frame = job.render(1).expect("frame");
        assert_eq!(pixel(&frame, 16, 12), [0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn true_dot_profile_keeps_radial_glow_and_aa() {
        assert_eq!(true_dot_alpha(0.0, 0.1, 2.0), 1.0);
        let midpoint = true_dot_alpha(0.5, 0.1, 2.0);
        assert!((midpoint - 0.25).abs() < 1e-12);
        assert_eq!(true_dot_alpha(1.0, 0.1, 2.0), 0.0);
        assert_eq!(true_dot_alpha(1.1, 0.1, 0.0), 0.0);
    }

    #[test]
    fn perspective_attributes_use_inverse_w_not_screen_linear_weights() {
        let attributes = |u: f64| Attributes {
            world: [u, 0.0, 0.0],
            normal: [0.0, 0.0, 1.0],
            color: [u, 0.0, 0.0, 1.0],
            uv: [u, 0.0],
            opacity: 1.0,
        };
        let triangle = RasterTriangle {
            vertices: [
                RasterVertex {
                    attributes: attributes(0.0),
                    screen: [0.0, 0.0],
                    inverse_w: 1.0,
                    ndc_z: 0.0,
                },
                RasterVertex {
                    attributes: attributes(1.0),
                    screen: [1.0, 0.0],
                    inverse_w: 0.5,
                    ndc_z: 0.0,
                },
                RasterVertex {
                    attributes: attributes(0.0),
                    screen: [0.0, 1.0],
                    inverse_w: 1.0,
                    ndc_z: 0.0,
                },
            ],
            bounds: [0.0, 0.0, 1.0, 1.0],
        };
        let (got, _) =
            perspective_attributes(&triangle, [0.25, 0.5, 0.25]).expect("finite weights");
        assert!((got.uv[0] - 1.0 / 3.0).abs() < 1e-12);
        assert_ne!(got.uv[0], 0.5, "screen-linear interpolation is wrong");
    }

    #[test]
    fn image_quad_preserves_top_left_orientation_through_rasterization() {
        let camera = camera();
        let texture = Texture::from_rgba8(
            2,
            2,
            &[
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
            crate::texture::TextureEncoding::Linear,
        )
        .expect("texture");
        // The quad covers the camera's own 4:3 frame.
        let half_width = camera.frame().width() / 2.0;
        let half_height = camera.frame().height() / 2.0;
        let normal = [0.0, 0.0, 1.0];
        let mesh = SurfaceMesh::from_uv_grid(
            vec![
                SurfaceVertex::textured([-half_width, half_height, 0.0], normal, [0.0, 0.0], 1.0),
                SurfaceVertex::textured([-half_width, -half_height, 0.0], normal, [0.0, 1.0], 1.0),
                SurfaceVertex::textured([half_width, half_height, 0.0], normal, [1.0, 0.0], 1.0),
                SurfaceVertex::textured([half_width, -half_height, 0.0], normal, [1.0, 1.0], 1.0),
            ],
            (2, 2),
        )
        .expect("image quad");
        let draw = SurfaceDraw::image(&mesh, &texture);
        let draws = [ThreeDDraw::Surface(draw)];
        let frame = ThreeDJob::new(&camera, &draws, Tiling::default())
            .expect("job")
            .render(1)
            .expect("frame");

        let red = pixel(&frame, 8, 6);
        let green = pixel(&frame, 24, 6);
        let blue = pixel(&frame, 8, 18);
        let white = pixel(&frame, 24, 18);
        assert!(red[0] > 0.8 && red[1] < 0.1 && red[2] < 0.1);
        assert!(green[0] < 0.1 && green[1] > 0.8 && green[2] < 0.1);
        assert!(blue[0] < 0.1 && blue[1] < 0.1 && blue[2] > 0.8);
        assert!(white[0] > 0.8 && white[1] > 0.8 && white[2] > 0.8);
    }

    #[test]
    fn textured_surface_dark_shift_and_alpha_policy_match_the_reference() {
        let light = Texture::from_rgba8(
            1,
            1,
            &[255, 255, 255, 64],
            crate::texture::TextureEncoding::Linear,
        )
        .expect("light");
        let dark = Texture::from_rgba8(
            1,
            1,
            &[0, 0, 0, 255],
            crate::texture::TextureEncoding::Linear,
        )
        .expect("dark");
        let attributes = Attributes {
            world: [0.0; 3],
            normal: normalize(crate::camera::DEFAULT_LIGHT_POSITION).expect("light direction"),
            color: [1.0; 4],
            uv: [0.5, 0.5],
            opacity: 0.5,
        };
        let surface = Shader::Texture {
            material: TextureMaterial::surface(&light, Some(&dark)),
            shading: [0.0; 3],
            light_position: crate::camera::DEFAULT_LIGHT_POSITION,
            camera_position: [0.0, 0.0, 10.0],
        };
        let lit = shade(surface, attributes).expect("opaque-enough surface sample");
        assert!(lit.r > 0.99 && lit.g > 0.99 && lit.b > 0.99);
        assert_eq!(lit.a, 0.5, "TexturedSurface overrides sampled alpha");

        let dark_attributes = Attributes {
            normal: mul(attributes.normal, -1.0),
            ..attributes
        };
        let unlit = shade(surface, dark_attributes).expect("dark sample");
        assert!(unlit.r < 0.01 && unlit.g < 0.01 && unlit.b < 0.01);

        let interpolated_normal = Attributes {
            normal: mul(attributes.normal, 0.1),
            ..attributes
        };
        let transition = shade(surface, interpolated_normal).expect("transition sample");
        assert!(
            (transition.r - smoothstep(-DARK_SHIFT, DARK_SHIFT, 0.1)).abs() < 2e-6,
            "the fragment shader uses the interpolated unit-normal varying \
             without renormalizing it"
        );

        let image = Shader::Texture {
            material: TextureMaterial::image(&light),
            shading: [0.0; 3],
            light_position: crate::camera::DEFAULT_LIGHT_POSITION,
            camera_position: [0.0, 0.0, 10.0],
        };
        let image_sample = shade(image, attributes).expect("image sample");
        assert!((image_sample.a - (64.0 / 255.0) * 0.5).abs() < 2e-6);
    }

    #[test]
    fn shared_triangle_edge_is_half_open() {
        let attributes = Attributes {
            world: [0.0; 3],
            normal: [0.0, 0.0, 1.0],
            color: [1.0; 4],
            uv: [0.0; 2],
            opacity: 0.5,
        };
        let vertex = |screen| RasterVertex {
            attributes,
            screen,
            inverse_w: 1.0,
            ndc_z: 0.0,
        };
        let first = RasterTriangle {
            vertices: [vertex([0.0, 0.0]), vertex([2.0, 0.0]), vertex([0.0, 2.0])],
            bounds: [0.0, 0.0, 2.0, 2.0],
        };
        let second = RasterTriangle {
            vertices: [vertex([2.0, 0.0]), vertex([2.0, 2.0]), vertex([0.0, 2.0])],
            bounds: [0.0, 0.0, 2.0, 2.0],
        };
        let sample = [1.0, 1.0];
        let accepted = [&first, &second]
            .into_iter()
            .filter(|triangle| barycentric(triangle, sample).is_some())
            .count();
        assert_eq!(accepted, 1, "a shared edge must composite exactly once");
    }

    fn shared_edge_camera() -> Camera {
        let mut frame = crate::camera::CameraFrame::default();
        frame.set_shape([6.0, 4.0]).unwrap();
        Camera::new(crate::camera::CameraConfig {
            resolution: (96, 64),
            frame,
            background: color("#000000", 0.0),
            ..crate::camera::CameraConfig::default()
        })
        .unwrap()
    }

    fn shared_edge_quad() -> [SurfaceVertex; 4] {
        let half = 25.0 / 16.0;
        [
            ([-half, half, 0.0], [0.0, 0.0]),
            ([-half, -half, 0.0], [0.0, 1.0]),
            ([half, half, 0.0], [1.0, 0.0]),
            ([half, -half, 0.0], [1.0, 1.0]),
        ]
        .map(|(point, uv)| SurfaceVertex::textured(point, [0.0, 0.0, 1.0], uv, 0.5))
    }

    #[test]
    fn projected_shared_edge_has_one_owner_without_changing_interior_weights() {
        let camera = shared_edge_camera();
        let projected = shared_edge_quad().map(|vertex| ProjectedVertex {
            clip: camera.project(vertex.point, 0.0).clip,
            attributes: Attributes {
                world: vertex.point,
                normal: vertex.normal,
                color: rgba_array(vertex.color),
                uv: vertex.uv,
                opacity: vertex.opacity,
            },
        });
        let make_triangle = |indices: [usize; 3]| {
            raster_triangle(indices.map(|index| projected[index]), camera.pixel_shape()).unwrap()
        };
        let original = [[0, 1, 2], [3, 2, 1]];
        let triangles = original.map(make_triangle);
        let [ul, ur, dl] = triangles[0].vertices.map(|vertex| vertex.screen);
        // This real image projection rounds only the left x coordinate up.
        assert_eq!(ul, [23.0_f64.next_up(), 7.0]);
        assert_eq!(ur, [73.0, 7.0]);
        assert_eq!(dl, [23.0_f64.next_up(), 57.0]);
        let formerly_missing = [35.5, 44.5];
        assert_eq!(orient(ur, dl, formerly_missing), 0.0);
        assert!(orient(dl, ur, formerly_missing) < 0.0);

        // Keep the pre-fix interpolation bits at an ordinary interior sample.
        assert_eq!(
            barycentric(&triangles[0], [35.5, 19.5])
                .unwrap()
                .map(f64::to_bits),
            [
                0x3fe0_0000_0000_0000,
                0x3fcf_ffff_ffff_fffd,
                0x3fd0_0000_0000_0000
            ]
        );
        for permutation in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 2, 0],
            [1, 0, 2],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let triangles =
                original.map(|indices| make_triangle(permutation.map(|index| indices[index])));
            for x in 23..73 {
                let y = f64::from(79 - x) + 0.5;
                for y in [y.next_down(), y, y.next_up()] {
                    let sample = [f64::from(x) + 0.5, y];
                    assert_eq!(
                        triangles
                            .iter()
                            .filter(|triangle| barycentric(triangle, sample).is_some())
                            .count(),
                        1,
                        "shared sample {sample:?}, vertex order {permutation:?}"
                    );
                }
            }
            // No epsilon may expand the quad, even by one representable step.
            for sample in [
                [23.0, 19.5],
                [73.0_f64.next_up(), 19.5],
                [35.5, 7.0_f64.next_down()],
                [35.5, 57.0_f64.next_up()],
            ] {
                assert!(
                    triangles
                        .iter()
                        .all(|triangle| barycentric(triangle, sample).is_none()),
                    "outside sample {sample:?}, vertex order {permutation:?}"
                );
            }
        }
    }

    #[test]
    fn projected_shared_edge_composites_once_across_winding_order_and_threads() {
        let camera = shared_edge_camera();
        let texture =
            Texture::from_rgba8(1, 1, &[255; 4], crate::texture::TextureEncoding::Linear).unwrap();
        let mut expected = None;
        for reverse_winding in [false, true] {
            for reverse_order in [false, true] {
                let mut triangles = [[0, 1, 2], [3, 2, 1]];
                if reverse_winding {
                    for triangle in &mut triangles {
                        triangle.swap(1, 2);
                    }
                }
                if reverse_order {
                    triangles.swap(0, 1);
                }
                let mesh = SurfaceMesh::new(
                    shared_edge_quad().to_vec(),
                    triangles.into_iter().flatten().collect(),
                )
                .unwrap();
                let draws = [ThreeDDraw::Surface(SurfaceDraw::image(&mesh, &texture))];
                let job = ThreeDJob::new(&camera, &draws, Tiling::default()).unwrap();
                let one = job.render(1).unwrap();
                // A single half-opacity white quad over transparent black is
                // exactly [1, 1, 1, .5]. A gap gives alpha 0; overlap gives .75.
                for y in 0..64 {
                    for x in 0..96 {
                        let wanted = if (23..73).contains(&x) && (7..57).contains(&y) {
                            [1.0, 1.0, 1.0, 0.5]
                        } else {
                            [0.0; 4]
                        };
                        assert_eq!(
                            pixel(&one, x, y),
                            wanted,
                            "pixel {x},{y}, reversed winding {reverse_winding}, order {reverse_order}"
                        );
                    }
                }
                if let Some(expected) = &expected {
                    assert_eq!(one.as_bytes(), expected);
                } else {
                    expected = Some(one.as_bytes().to_vec());
                }
                for threads in [4, 16] {
                    assert_eq!(job.render(threads).unwrap().as_bytes(), one.as_bytes());
                }
            }
        }
    }

    #[test]
    fn moved_light_changes_the_lighting_frame_and_threads_do_not() {
        let mut camera = camera();
        let mesh = full_triangle(0.0, color("#666666", 1.0));
        let draw = SurfaceDraw::new(&mesh);
        let draws = [ThreeDDraw::Surface(draw)];
        let first = ThreeDJob::new(&camera, &draws, Tiling::default())
            .expect("job")
            .render(1)
            .expect("frame");

        camera
            .set_light_source_position([0.0, 0.0, -10.0])
            .expect("light");
        let moved_job = ThreeDJob::new(&camera, &draws, Tiling::default()).expect("job");
        let moved_one = moved_job.render(1).expect("frame");
        let moved_four = moved_job.render(4).expect("frame");
        let moved_sixteen = moved_job.render(16).expect("frame");
        assert_ne!(sha256(first.as_bytes()), sha256(moved_one.as_bytes()));
        assert_eq!(moved_one.as_bytes(), moved_four.as_bytes());
        assert_eq!(moved_one.as_bytes(), moved_sixteen.as_bytes());
    }

    #[test]
    fn distant_finite_light_preserves_directional_surface_lighting() {
        let mut camera = camera();
        let paint = color("#666666", 1.0);
        let mesh = full_triangle(0.0, paint);
        let mut draw = SurfaceDraw::new(&mesh);
        draw.shading = [0.5, 0.0, 0.0];
        let draws = [ThreeDDraw::Surface(draw)];

        // At both distances, the rounded light direction's z component is
        // exactly one at every vertex. Only the latter squared length
        // overflows; the finite authored light must still illuminate +z.
        camera.set_light_source_position([0.0, 0.0, 1e100]).unwrap();
        let expected = ThreeDJob::new(&camera, &draws, Tiling::default())
            .unwrap()
            .render(1)
            .unwrap();
        assert!(pixel(&expected, 16, 12)[0] > paint.r);
        camera.set_light_source_position([0.0, 0.0, 1e200]).unwrap();
        let job = ThreeDJob::new(&camera, &draws, Tiling::default()).unwrap();
        for threads in [1, 4, 16] {
            assert_eq!(job.render(threads).unwrap().as_bytes(), expected.as_bytes());
        }
    }

    #[test]
    fn mixed_vector_camera_derivation_is_revisioned_bit_locked_and_thread_independent() {
        let mut camera = camera();
        let square = path_points(
            &[
                [-2.5, -2.0, 0.5],
                [2.5, -2.0, 0.5],
                [2.5, 2.0, 0.5],
                [-2.5, 2.0, 0.5],
            ],
            true,
        );
        let plan = vector_plan(
            &square,
            [0.0, 0.5, 1.0, 0.7],
            [1.0, 1.0, 1.0, 1.0],
            8.0,
            camera.revision(),
            |uniforms| {
                uniforms.flat_stroke = true;
                uniforms.scale_stroke_with_zoom = true;
            },
        );
        let original_segments = plan.segments().to_vec();
        let surface = full_triangle(-1.5, color("#301050", 1.0));
        let mut surface_draw = SurfaceDraw::new(&surface);
        surface_draw.shading = [0.0; 3];
        surface_draw.depth_test = false;
        let draws = [
            ThreeDDraw::Surface(surface_draw),
            ThreeDDraw::Vector(VectorDraw::new(&plan, 0)),
            ThreeDDraw::TrueDot(TrueDotDraw::glow(
                [0.0, 0.0, 1.0],
                0.8,
                color("#FF8030", 0.8),
            )),
        ];
        let before = ThreeDJob::new(&camera, &draws, Tiling::default()).expect("job");
        assert_eq!(before.camera_revision(), camera.revision());
        let one = before.render(1).expect("frame");
        let four = before.render(4).expect("frame");
        let sixteen = before.render(16).expect("frame");
        assert_eq!(one.as_bytes(), four.as_bytes());
        assert_eq!(one.as_bytes(), sixteen.as_bytes());
        // Adjudicated 2026-10-23 (fm-fxov, BN-25): this 32x24 camera now
        // shows its own 10.67 x 8 frame at 3 px per unit on both axes, so the
        // 5 x 4 square at z = 0.5 (perspective 1.055x) draws about 16 x 13 px.
        // Before, x was projected with the 16:9 factor and the square drew
        // about 9 x 9.5 px, near square; that frame hashed e13a7041... The
        // projection itself is proved
        // by camera::tests::every_output_aspect_projects_its_own_frame_with_square_pixels.
        // Adjudicated 2026-07-28 (fm-diu): perspective strokes now minimize
        // `distance - half_width` per curve before choosing the winning color,
        // width and depth. The previous digest is restored if that law is
        // reverted, and
        // `perspective_stroke_minimizes_signed_excess_before_choosing_a_curve`
        // independently proves why nearest-curve-first is the wrong image.
        assert_eq!(
            sha256(one.as_bytes()).to_hex(),
            "14a81c64673f97493cbe08bcaf6b81f9ae5d46deb9f0fe19a7397e973a2e291c",
            "mixed vector/3D self-golden"
        );

        let old_revision = camera.revision();
        camera
            .frame_mut()
            .set_center([0.75, 0.0, 0.0])
            .expect("camera move");
        let moved = ThreeDJob::new(&camera, &draws, Tiling::default()).expect("moved job");
        assert!(moved.camera_revision() > old_revision);
        assert_eq!(
            plan.segments(),
            original_segments,
            "camera invalidation must not mutate object-space geometry"
        );
        assert_ne!(
            sha256(one.as_bytes()),
            sha256(moved.render(1).expect("moved frame").as_bytes())
        );
    }
}
