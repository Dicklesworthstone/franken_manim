//! The standard-only Metal annex executor.
//!
//! This module is the production descendant of G0-8 and G0-8b. It derives a
//! packed, single-typed device layouts from the same prepared [`FrameJob`] and
//! [`ThreeDJob`] the CPU engines consume, dispatches only through frankentorch's
//! safe generic gateway, and keeps its output surfaces alive across frames. The
//! semantic front-end, painter-ordered CSR command runs, fill-before-stroke
//! rule, camera clipping, and affine preparation therefore have one authority.
//!
//! The annex never participates in `certified`. Its public preview composition
//! root reports whether Metal actually produced a frame or whether the declared
//! fast-CPU fallback did; CPU bytes are never published under a Metal identity.

use std::fmt;
use std::time::{Duration, Instant};

use fmn_frame::{ChromaSiting, ColorRange, FrameBuffer, FrameError, FrameLayout, PixelFormat};
use fmn_hash::{Digest, Schema, Writer, sha256};
use fmn_mobject::JointType;
use ft_kernel_metal::Error as GatewayError;
use ft_kernel_metal::compute::{Gateway, Grid, MathMode, Pipeline, SharedBuffer};
#[cfg(feature = "synthetic-input")]
pub use ft_kernel_metal::presentation::SyntheticInput;
pub use ft_kernel_metal::presentation::{
    ButtonSet, INPUT_QUEUE_CAPACITY, InputEvent, LogicalPoint, Modifiers, PixelDensity,
    PointerButton, PresentOutcome, PresentationError, PresentationPipelineInfo, PresentationState,
    ScrollUnit, SurfaceMetrics,
};
use ft_kernel_metal::presentation::{NativePresenter, PresentationConfig};

use crate::bloom::{BLOOM_BAND_ROWS, BLOOM_SCRATCH_BYTES_PER_PIXEL, Bloom};
use crate::engine::{AaPolicy, Draw, EngineIdentity, FrameConfig, FrameJob, FrameJobError};
use crate::fill::MonoTable;
use crate::plan::RenderPlan;
use crate::texture::{Texture, TextureWrap};
use crate::three_d::{CompiledPrimitive, RasterTriangle, Shader, TextureMaterial, ThreeDJob};
use crate::{Binning, Segment};

const KERNEL_SOURCE: &str = include_str!("shaders/metal.metal");
const RASTER_KERNEL: &str = "fmn_render_frame";
const THREE_D_KERNEL: &str = "fmn_render_three_d";
const RGBA8_KERNEL: &str = "fmn_rgba16f_to_rgba8";
const NV12_KERNEL: &str = "fmn_rgba16f_to_nv12";
const P010_KERNEL: &str = "fmn_rgba16f_to_p010";
const BLOOM_ROWS_KERNEL: &str = "fmn_bloom_rows";
const BLOOM_COLUMNS_KERNEL: &str = "fmn_bloom_columns";
const BLOOM_KERNELS: &str = "fmn_bloom_rows and fmn_bloom_columns";
const SEGMENT_ARC_INTERVALS: usize = 16;
const SEGMENT_ARC_VALUES: usize = SEGMENT_ARC_INTERVALS + 1;
const SEGMENT_STRIDE: usize = 8 + SEGMENT_ARC_VALUES + 1;
const PIECE_STRIDE: usize = 6;
const JOIN_STRIDE: usize = 13;
const STATION_STRIDE: usize = 5;
const DRAW_U32_STRIDE: usize = 10;
const DRAW_F32_STRIDE: usize = 8;
const STYLE_STRIDE: usize = 20;
const THREE_D_VERTEX_STRIDE: usize = 17;
const THREE_D_TRIANGLE_STRIDE: usize = THREE_D_VERTEX_STRIDE * 3;
const THREE_D_DRAW_U32_STRIDE: usize = 5;
const THREE_D_DRAW_F32_STRIDE: usize = 24;
const THREE_D_TEXTURE_U32_STRIDE: usize = 8;
/// A draw row's texture row when it samples none, and a texture row's dark
/// texture when it has none.
const THREE_D_NO_TEXTURE: u32 = u32::MAX;
const STATUS_COMPLETE: u32 = 0x464d_4e4d;
const TRANSFER_TILE: usize = 16;
const TRANSFER_TABLE_ENTRIES: usize = 1 << 16;
const TRANSFER_TABLE_WORDS_PER_PLANE: usize = TRANSFER_TABLE_ENTRIES / 4;
const TRANSFER_TABLE_WORDS: usize = TRANSFER_TABLE_WORDS_PER_PLANE * 2;

const DRAW_FILL: u32 = 1 << 0;
const DRAW_STROKE: u32 = 1 << 1;
const STROKE_BEHIND: u32 = 1 << 2;
const FLAT_FILL: u32 = 1 << 3;
const MULTI_CONTOUR_GRADIENT: u32 = 1 << 4;
const THREE_D_SHADER_GOURAUD: u32 = 1;
const THREE_D_SHADER_DOT: u32 = 2;
const THREE_D_SHADER_TEXTURE: u32 = 3;

/// Canonical schema for the annex-specific half of C7.
pub const METAL_BACKEND_SCHEMA: Schema = Schema::new(*b"FMNM", 1, 0, 1);

/// Canonical schema for native Studio presentation provenance.
pub const NATIVE_PREVIEW_BACKEND_SCHEMA: Schema = Schema::new(*b"FMNP", 1, 0, 1);

/// Version-1 maximum linear-channel error for Metal versus certified.
///
/// The production three-frame corpus measures `0.1376953125` at the inner
/// border of one curved fill. This is the already-characterized `f32`
/// nearest-point conditioning residual from G0-8, not fill-area drift; the
/// blocking budget leaves roughly five percent headroom.
pub const METAL_VISUAL_BUDGET_V1_MAX_CHANNEL_ERROR: f64 = 0.145;

/// Version-1 RMS linear-channel error for Metal versus certified.
///
/// The production corpus maximum is `0.0020294770459577255`.
pub const METAL_VISUAL_BUDGET_V1_RMS_CHANNEL_ERROR: f64 = 0.002_14;

/// Version-1 minimum global sRGB-luma SSIM for Metal versus certified.
///
/// The production corpus minimum is `0.9998831140399521`; the bound applies
/// five percent headroom to perceptual distortion (`1 - SSIM`).
pub const METAL_VISUAL_BUDGET_V1_MIN_SSIM: f64 = 0.999_87;

/// Version-1 maximum linear-channel error for prepared 3D triangles.
///
/// This separately gates fixed-grid Gouraud surfaces and true/glow dots because
/// their perspective interpolation and radial falloff do not exercise the 2D
/// curve-distance residual measured above. The production corpus measures one
/// binary16 step (`0.00048828125`); the bound leaves five percent headroom.
pub const METAL_THREE_D_VISUAL_BUDGET_V1_MAX_CHANNEL_ERROR: f64 = 0.000_513;

/// Version-1 RMS linear-channel error for prepared 3D triangles.
///
/// The production corpus measures `0.0000013473872790351067`.
pub const METAL_THREE_D_VISUAL_BUDGET_V1_RMS_CHANNEL_ERROR: f64 = 0.000_001_42;

/// Version-1 minimum global sRGB-luma SSIM for prepared 3D triangles.
///
/// The production corpus measures `1.0`; the smoke-alarm threshold leaves one
/// part per million for cross-device standard-mode arithmetic.
pub const METAL_THREE_D_VISUAL_BUDGET_V1_MIN_SSIM: f64 = 0.999_999;

/// Maximum encoded-code error for the GPU RGBA16F-to-RGBA8 transfer.
///
/// Both implementations index the same authoritative Reel transfer tables by
/// raw binary16 bits, so this is exact rather than a visual-equivalence budget.
pub const METAL_RGBA8_TRANSFER_V1_MAX_CODE_ERROR: u8 = 0;

/// A Metal dispatch could not truthfully produce the requested frame.
#[derive(Debug)]
pub enum MetalError {
    /// The backend-neutral front-end rejected stale or unsupported inputs.
    FrameJob(FrameJobError),
    /// The requested frame layout was invalid.
    Frame(FrameError),
    /// The sanctioned frankentorch gateway refused or failed the operation.
    Gateway(GatewayError),
    /// A host-side count or byte calculation overflowed.
    SizeOverflow(&'static str),
    /// The selected fine tile exceeds the compiled pipeline's occupancy limit.
    ThreadgroupTooLarge {
        /// Pipeline entry point.
        kernel: &'static str,
        /// Requested threads.
        requested: usize,
        /// Introspected pipeline maximum.
        maximum: usize,
    },
    /// The gateway returned success but not every dispatched group completed.
    ///
    /// The pinned gateway's synchronous dispatch does not expose Metal command
    /// buffer status. Every kernel therefore writes a fresh per-group sentinel,
    /// and the wrapper fails closed when a runtime device error leaves any
    /// sentinel unwritten.
    IncompleteDispatch {
        /// Pipeline entry point.
        kernel: &'static str,
        /// Groups whose sentinel was present.
        completed: usize,
        /// Groups dispatched.
        expected: usize,
    },
    /// A backend-specific invariant drifted from its shader mirror.
    Layout(&'static str),
    /// Full record stroke profiles require the CPU renderer until the Metal
    /// annex carries an equivalent station table. Never flatten them silently.
    UnsupportedStrokeProfile,
    /// Full fill boundary colors currently require the analytic CPU field.
    UnsupportedFillProfile,
    /// The prepared 3D painter sequence contains a primitive not yet mapped by
    /// this annex pipeline.
    UnsupportedThreeDPrimitive {
        /// Painter-sequence index.
        draw: usize,
        /// Stable primitive description.
        primitive: &'static str,
    },
    /// A [`ThreeDPipeline`] was asked for its renderer, or for a new frame,
    /// while a frame it was drawing was not yet collected; or its drawing
    /// thread had died with its renderer.
    Pipeline(&'static str),
}

impl MetalError {
    fn unavailable(&self) -> bool {
        matches!(self, Self::Gateway(GatewayError::Unavailable))
    }

    fn permits_preview_fallback(&self) -> bool {
        matches!(
            self,
            Self::Gateway(_)
                | Self::ThreadgroupTooLarge { .. }
                | Self::IncompleteDispatch { .. }
                | Self::Layout(_)
        )
    }
}

impl fmt::Display for MetalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameJob(error) => error.fmt(f),
            Self::Frame(error) => error.fmt(f),
            Self::Gateway(error) => error.fmt(f),
            Self::SizeOverflow(what) => write!(f, "{what} exceeds this platform"),
            Self::ThreadgroupTooLarge {
                kernel,
                requested,
                maximum,
            } => write!(
                f,
                "{kernel} needs {requested} threads per threadgroup; the pipeline permits {maximum}"
            ),
            Self::IncompleteDispatch {
                kernel,
                completed,
                expected,
            } => write!(
                f,
                "{kernel} completed {completed} of {expected} threadgroups"
            ),
            Self::Layout(message) => write!(f, "Metal derived-layout mismatch: {message}"),
            Self::UnsupportedFillProfile => {
                f.write_str("Metal does not support retained fill profiles")
            }
            Self::UnsupportedStrokeProfile => {
                f.write_str("Metal does not support retained stroke profiles")
            }
            Self::UnsupportedThreeDPrimitive { draw, primitive } => write!(
                f,
                "Metal 3D draw {draw} uses unsupported prepared primitive {primitive}"
            ),
            Self::Pipeline(message) => write!(f, "Metal 3D pipeline: {message}"),
        }
    }
}

impl std::error::Error for MetalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::FrameJob(error) => Some(error),
            Self::Frame(error) => Some(error),
            Self::Gateway(error) => Some(error),
            Self::SizeOverflow(_)
            | Self::ThreadgroupTooLarge { .. }
            | Self::IncompleteDispatch { .. }
            | Self::Layout(_)
            | Self::UnsupportedThreeDPrimitive { .. }
            | Self::UnsupportedStrokeProfile
            | Self::UnsupportedFillProfile
            | Self::Pipeline(_) => None,
        }
    }
}

impl From<FrameJobError> for MetalError {
    fn from(error: FrameJobError) -> Self {
        Self::FrameJob(error)
    }
}

impl From<FrameError> for MetalError {
    fn from(error: FrameError) -> Self {
        Self::Frame(error)
    }
}

impl From<GatewayError> for MetalError {
    fn from(error: GatewayError) -> Self {
        Self::Gateway(error)
    }
}

/// One production annex dispatch's PG-A and provenance record.
#[derive(Debug, Clone)]
pub struct MetalReport {
    /// Engine identity carried by the frame.
    pub identity: EngineIdentity,
    /// Metal device name.
    pub device: String,
    /// Whether the selected device reports unified memory.
    pub unified_memory: bool,
    /// Safe math is permanent for the first production annex.
    pub math_mode: &'static str,
    /// Hash of the exact embedded MSL source.
    pub kernel_digest: Digest,
    /// Hash of the exact binary16-to-byte tables resident on the device.
    pub transfer_table_digest: Digest,
    /// Fine-tile threads used by the raster pipeline.
    pub threads_per_threadgroup: usize,
    /// Raster pipeline occupancy ceiling.
    pub max_threads_per_threadgroup: usize,
    /// Raster pipeline SIMD execution width.
    pub thread_execution_width: usize,
    /// Bytes copied from the host into the frame's input buffers: new ones,
    /// or for the 3D route's tables the buffers the renderer keeps
    /// ([`MetalRenderer::resident_table_bytes`]).
    pub upload_bytes: usize,
    /// Frame-pixel bytes copied to the host for the requested output.
    ///
    /// Status sentinels are control-plane validation, not frame pixels. Native
    /// presentation reports zero here because its lifetime-held RGBA8 surface
    /// remains GPU-visible through the drawable handoff.
    pub readback_bytes: usize,
    /// Whether the renderer reused its lifetime-held raw surface.
    pub raw_surface_reused: bool,
    /// Whether a converted output surface was reused.
    pub output_surface_reused: bool,
    /// Host-observed prepare/upload/dispatch/output-handoff wall time.
    pub elapsed: Duration,
    /// Within `elapsed`, the host's time deriving the frame's tables from its
    /// job (the 3D route's [`PreparedThreeDFrame`]); `None` for a route that
    /// does not time it.
    pub prepare: Option<Duration>,
    /// Within `elapsed`, the device's own time for the frame's 3D raster
    /// kernel and, when the frame has one, its bloom: from when the GPU
    /// started each command buffer to when it finished it (Metal's
    /// `GPUStartTime` and `GPUEndTime`), summed. It leaves out encoding,
    /// queueing, the host's wait and the transfer to the output format.
    /// `None` for a route that does not measure it.
    pub device_seconds: Option<f64>,
    /// Format copied back to the host.
    pub output_format: PixelFormat,
    /// Quantization range for a planar YUV output.
    pub color_range: Option<ColorRange>,
    /// Chroma siting for a planar YUV output.
    pub chroma_siting: Option<ChromaSiting>,
}

impl MetalReport {
    /// Stable annex backend identity for C7.
    ///
    /// Timing and per-frame byte counts are observations, not identity, and are
    /// deliberately excluded.
    #[must_use]
    pub fn backend_journal(&self) -> Vec<u8> {
        let mut writer = Writer::new(METAL_BACKEND_SCHEMA);
        writer.put_str(self.identity.engine.name());
        writer.put_u32(self.identity.renderer_version);
        writer.put_str(&self.device);
        writer.put_bool(self.unified_memory);
        writer.put_str(self.math_mode);
        writer.put_bytes(self.kernel_digest.as_bytes());
        writer.put_u64(self.threads_per_threadgroup as u64);
        writer.put_u64(self.max_threads_per_threadgroup as u64);
        writer.put_u64(self.thread_execution_width as u64);
        writer.put_str(format_name(self.output_format));
        writer.put_bytes(self.transfer_table_digest.as_bytes());
        writer.put_str(color_range_name(self.color_range));
        writer.put_str(chroma_siting_name(self.chroma_siting));
        writer
            .finish()
            .expect("the fixed-size Metal backend identity fits the schema limits")
    }

    /// Digest of [`MetalReport::backend_journal`].
    #[must_use]
    pub fn backend_digest(&self) -> Digest {
        sha256(&self.backend_journal())
    }

    /// Measured whole-call frame rate, when the timer had nonzero resolution.
    #[must_use]
    pub fn frames_per_second(&self) -> Option<f64> {
        let seconds = self.elapsed.as_secs_f64();
        (seconds > 0.0).then_some(1.0 / seconds)
    }
}

/// A native Studio frame could not render or reach its drawable.
#[derive(Debug)]
pub enum NativePreviewError {
    /// Lumen could not produce the lifetime-held RGBA8 surface.
    Render(MetalError),
    /// Frankentorch could not create, update, or present the native surface.
    Presentation(PresentationError),
}

impl NativePreviewError {
    /// Declared CPU-stream fallback, when this failure is backend-local.
    ///
    /// Caller input, frame-layout, and size failures remain errors. An
    /// unsupported 3D primitive is a frame-local fallback; other admitted
    /// backend and presentation failures demote the native route.
    #[must_use]
    pub fn stream_fallback(&self) -> Option<PreviewFallback> {
        match self {
            Self::Render(MetalError::Gateway(GatewayError::Unavailable))
            | Self::Presentation(PresentationError::Unavailable) => {
                Some(PreviewFallback::Unavailable)
            }
            Self::Render(
                error @ (MetalError::UnsupportedThreeDPrimitive { .. }
                | MetalError::UnsupportedStrokeProfile
                | MetalError::UnsupportedFillProfile),
            ) => Some(PreviewFallback::Unsupported(error.to_string())),
            Self::Render(error) if error.permits_preview_fallback() => {
                Some(PreviewFallback::BackendFailure(error.to_string()))
            }
            Self::Presentation(
                error @ (PresentationError::WrongThread
                | PresentationError::Window(_)
                | PresentationError::Pipeline(_)
                | PresentationError::Closed
                | PresentationError::CommandBuffer(_)),
            ) => Some(PreviewFallback::BackendFailure(error.to_string())),
            Self::Render(_)
            | Self::Presentation(
                PresentationError::InvalidDimensions { .. }
                | PresentationError::InvalidStride { .. }
                | PresentationError::SizeOverflow
                | PresentationError::BufferTooSmall { .. },
            ) => None,
        }
    }

    /// Declared fallback during native-route construction.
    ///
    /// A missing Metal device and presentation-surface failures may select the
    /// CPU stream. Renderer shader or pipeline construction failures remain
    /// product errors instead of being hidden by fallback.
    #[must_use]
    pub fn construction_stream_fallback(&self) -> Option<PreviewFallback> {
        match self {
            Self::Render(MetalError::Gateway(GatewayError::Unavailable))
            | Self::Presentation(_) => self.stream_fallback(),
            Self::Render(_) => None,
        }
    }

    /// Whether this is a per-frame capability gap rather than a dead backend.
    #[must_use]
    pub fn is_frame_local_unsupported(&self) -> bool {
        matches!(
            self,
            Self::Render(
                MetalError::UnsupportedThreeDPrimitive { .. }
                    | MetalError::UnsupportedStrokeProfile
                    | MetalError::UnsupportedFillProfile
            )
        )
    }
}

impl fmt::Display for NativePreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Render(error) => error.fmt(f),
            Self::Presentation(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for NativePreviewError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Render(error) => Some(error),
            Self::Presentation(error) => Some(error),
        }
    }
}

impl From<MetalError> for NativePreviewError {
    fn from(error: MetalError) -> Self {
        Self::Render(error)
    }
}

impl From<PresentationError> for NativePreviewError {
    fn from(error: PresentationError) -> Self {
        Self::Presentation(error)
    }
}

/// PG-A evidence for one native Studio presentation attempt.
#[derive(Debug, Clone)]
pub struct NativePreviewReport {
    /// Lumen render and transfer facts; `readback_bytes` is always zero.
    pub metal: MetalReport,
    /// Occupancy facts for frankentorch's drawable transfer pipeline.
    pub presentation: PresentationPipelineInfo,
    /// Whether a drawable was presented or temporarily unavailable.
    pub outcome: PresentOutcome,
}

impl NativePreviewReport {
    /// Stable combined renderer/presentation backend identity.
    #[must_use]
    pub fn backend_journal(&self) -> Vec<u8> {
        let mut writer = Writer::new(NATIVE_PREVIEW_BACKEND_SCHEMA);
        writer.put_bytes(&self.metal.backend_journal());
        writer.put_str("native-cametal-layer");
        writer.put_u64(self.presentation.threads_per_threadgroup[0] as u64);
        writer.put_u64(self.presentation.threads_per_threadgroup[1] as u64);
        writer.put_u64(self.presentation.max_threads_per_threadgroup as u64);
        writer.put_u64(self.presentation.thread_execution_width as u64);
        writer
            .finish()
            .expect("the fixed-size native preview identity fits the schema limits")
    }

    /// Digest of [`NativePreviewReport::backend_journal`].
    #[must_use]
    pub fn backend_digest(&self) -> Digest {
        sha256(&self.backend_journal())
    }

    /// Frame-pixel bytes copied back to host memory.
    #[must_use]
    pub fn frame_pixel_readback_bytes(&self) -> usize {
        self.metal.readback_bytes
    }
}

/// Why Studio preview used the CPU route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewFallback {
    /// This target or machine has no usable Metal device.
    Unavailable,
    /// The current prepared frame uses an annex feature that has not landed.
    Unsupported(String),
    /// A device existed but a later annex operation failed.
    BackendFailure(String),
}

/// Which engine actually produced a preview frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewRoute {
    /// Metal produced the pixels.
    Metal,
    /// Fast CPU produced the pixels for the recorded reason.
    FastCpu(PreviewFallback),
}

/// One Studio-ready RGBA8 frame with truthful execution provenance.
#[derive(Debug)]
pub struct PreviewFrame {
    /// Tight, top-row-first RGBA8 pixels.
    pub frame: FrameBuffer,
    /// Actual execution route.
    pub route: PreviewRoute,
    /// PG-A record when Metal ran.
    pub metal: Option<MetalReport>,
}

impl PreviewFrame {
    /// The engine identity that truthfully produced these bytes.
    #[must_use]
    pub fn identity(&self) -> EngineIdentity {
        match self.route {
            PreviewRoute::Metal => EngineIdentity::metal(),
            PreviewRoute::FastCpu(_) => EngineIdentity::fast(),
        }
    }
}

/// Studio's renderer-owned selection and fallback boundary.
pub enum PreviewRenderer {
    /// Supported Metal device and compiled pipelines.
    Metal(Box<MetalRenderer>),
    /// Declared CPU fallback.
    FastCpu(PreviewFallback),
}

impl fmt::Debug for PreviewRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Metal(renderer) => f.debug_tuple("Metal").field(renderer).finish(),
            Self::FastCpu(reason) => f.debug_tuple("FastCpu").field(reason).finish(),
        }
    }
}

impl PreviewRenderer {
    /// Prefer Metal and select the CPU fallback only when Metal is unavailable.
    ///
    /// A shader or pipeline error on a machine that claims Metal is a product
    /// defect and is returned, not mislabeled as hardware absence.
    pub fn new() -> Result<Self, MetalError> {
        match MetalRenderer::new() {
            Ok(renderer) => Ok(Self::Metal(Box::new(renderer))),
            Err(error) if error.unavailable() => Ok(Self::FastCpu(PreviewFallback::Unavailable)),
            Err(error) => Err(error),
        }
    }

    /// Render a Studio-ready RGBA8 frame.
    ///
    /// A runtime backend failure demotes this renderer to fast CPU and returns
    /// the CPU frame without turning a live preview dark. The returned route
    /// and identity make that fallback observable.
    pub fn render(
        &mut self,
        plan: &RenderPlan,
        mono: &MonoTable,
        binning: &Binning,
        config: FrameConfig,
        cpu_threads: usize,
    ) -> Result<PreviewFrame, MetalError> {
        let mut transient = false;
        let reason = match self {
            Self::Metal(renderer) => match renderer.render_rgba8(plan, mono, binning, config) {
                Ok((frame, report)) => {
                    return Ok(PreviewFrame {
                        frame,
                        route: PreviewRoute::Metal,
                        metal: Some(report),
                    });
                }
                Err(
                    error @ (MetalError::UnsupportedStrokeProfile
                    | MetalError::UnsupportedFillProfile),
                ) => {
                    transient = true;
                    PreviewFallback::Unsupported(error.to_string())
                }
                Err(error) if error.permits_preview_fallback() => {
                    PreviewFallback::BackendFailure(error.to_string())
                }
                Err(error) => return Err(error),
            },
            Self::FastCpu(reason) => reason.clone(),
        };
        if !transient {
            *self = Self::FastCpu(reason.clone());
        }
        let frame = render_cpu_rgba8(plan, mono, binning, config, cpu_threads)?;
        Ok(PreviewFrame {
            frame,
            route: PreviewRoute::FastCpu(reason),
            metal: None,
        })
    }

    /// Render a prepared 3D Studio frame through the same truthful annex/fallback
    /// boundary.
    ///
    /// An unsupported prepared primitive falls back for this frame only; it does
    /// not poison a healthy Metal device. A runtime backend failure retains the
    /// existing permanent demotion policy.
    pub fn render_three_d(
        &mut self,
        job: &ThreeDJob<'_>,
        cpu_threads: usize,
    ) -> Result<PreviewFrame, MetalError> {
        let mut transient = None;
        let reason = match self {
            Self::Metal(renderer) => match renderer.render_three_d_rgba8(job) {
                Ok((frame, report)) => {
                    return Ok(PreviewFrame {
                        frame,
                        route: PreviewRoute::Metal,
                        metal: Some(report),
                    });
                }
                Err(
                    error @ (MetalError::UnsupportedThreeDPrimitive { .. }
                    | MetalError::UnsupportedStrokeProfile
                    | MetalError::UnsupportedFillProfile),
                ) => {
                    let reason = PreviewFallback::Unsupported(error.to_string());
                    transient = Some(reason.clone());
                    reason
                }
                Err(error) if error.permits_preview_fallback() => {
                    PreviewFallback::BackendFailure(error.to_string())
                }
                Err(error) => return Err(error),
            },
            Self::FastCpu(reason) => reason.clone(),
        };
        if transient.is_none() {
            *self = Self::FastCpu(reason.clone());
        }
        let frame = render_cpu_three_d_rgba8(job, cpu_threads)?;
        Ok(PreviewFrame {
            frame,
            route: PreviewRoute::FastCpu(reason),
            metal: None,
        })
    }
}

/// Lifetime-held Metal pipelines and output surfaces.
pub struct MetalRenderer {
    gateway: Gateway,
    raster: Pipeline,
    three_d: Pipeline,
    rgba8: Pipeline,
    nv12: Pipeline,
    p010: Pipeline,
    bloom_rows: Pipeline,
    bloom_columns: Pipeline,
    transfer_table: SharedBuffer,
    raw_surface: Option<SurfaceSlot>,
    output_surface: Option<OutputSurfaceSlot>,
    /// The bloom's row sums, kept with the raw surface they belong to.
    bloom_sums: Option<SurfaceSlot>,
    /// The rows the bloom works in at once ([`BLOOM_BAND_ROWS`]; tests
    /// take others: the bits do not depend on it).
    bloom_band_rows: u32,
    /// The last 3D frame's texels, kept for the next frame that samples the
    /// same textures (FL-033).
    resident_texels: Option<ResidentTexels>,
    /// The 3D route's tables on the device, in the order
    /// `dispatch_three_d` lists them, kept between frames (FL-033;
    /// [`reside_table`]).
    resident_tables: [Option<SharedBuffer>; THREE_D_TABLES],
    /// The last 3D frame's triangle rows on the host, which the next frame
    /// writes over rather than allocating and zeroing its own (FL-034;
    /// [`FlatThreeDFrame::derive_reusing`]). A frame holds them in place of
    /// these, never beside them.
    spare_triangles: Vec<f32>,
    device: String,
    unified_memory: bool,
    kernel_digest: Digest,
    transfer_table_digest: Digest,
}

impl fmt::Debug for MetalRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetalRenderer")
            .field("device", &self.device)
            .field("unified_memory", &self.unified_memory)
            .field(
                "raw_surface_bytes",
                &self.raw_surface.as_ref().map(|s| s.bytes),
            )
            .field(
                "output_surface_bytes",
                &self
                    .output_surface
                    .as_ref()
                    .map(|surface| surface.layout.total_bytes()),
            )
            .field("resident_texel_bytes", &self.resident_texel_bytes())
            .field("bloom_scratch_bytes", &self.bloom_scratch_bytes())
            .field("resident_table_bytes", &self.resident_table_bytes())
            .field("spare_triangle_bytes", &self.spare_triangle_bytes())
            .finish_non_exhaustive()
    }
}

impl MetalRenderer {
    /// Whether the current target exposes a Metal gateway.
    #[must_use]
    pub fn is_available() -> bool {
        Gateway::open().is_ok()
    }

    /// Open the device and compile the embedded safe-math pipelines once.
    pub fn new() -> Result<Self, MetalError> {
        let gateway = Gateway::open()?;
        let library = gateway.library_with(KERNEL_SOURCE, MathMode::Safe)?;
        let raster = library.pipeline(RASTER_KERNEL)?;
        let three_d = library.pipeline(THREE_D_KERNEL)?;
        let rgba8 = library.pipeline(RGBA8_KERNEL)?;
        let nv12 = library.pipeline(NV12_KERNEL)?;
        let p010 = library.pipeline(P010_KERNEL)?;
        let bloom_rows = library.pipeline(BLOOM_ROWS_KERNEL)?;
        let bloom_columns = library.pipeline(BLOOM_COLUMNS_KERNEL)?;
        let (transfer_words, transfer_table_digest) = build_transfer_table();
        let transfer_table = gateway.buffer_u32(&transfer_words)?;
        Ok(Self {
            gateway,
            raster,
            three_d,
            rgba8,
            nv12,
            p010,
            bloom_rows,
            bloom_columns,
            transfer_table,
            raw_surface: None,
            output_surface: None,
            bloom_sums: None,
            bloom_band_rows: BLOOM_BAND_ROWS,
            resident_texels: None,
            resident_tables: Default::default(),
            spare_triangles: Vec::new(),
            device: gateway.device_name(),
            unified_memory: gateway.has_unified_memory(),
            kernel_digest: sha256(KERNEL_SOURCE.as_bytes()),
            transfer_table_digest,
        })
    }

    /// The bytes of the 3D texels the renderer keeps between frames: the
    /// last 3D frame's textures, which the next frame sampling the same
    /// textures (equal content digests and sizes, in the same order) binds
    /// instead of uploading them again. Zero before a 3D frame.
    #[must_use]
    pub fn resident_texel_bytes(&self) -> usize {
        self.resident_texels
            .as_ref()
            .map_or(0, |resident| resident.bytes)
    }

    /// The bytes of the bloom's row sums the renderer keeps on the device
    /// ([`Bloom::scratch_bytes`] of the last bloomed 3D frame: a band and
    /// the blur's reach, not the whole frame), reused by the next bloomed
    /// frame of the same size and reach. Zero before one.
    #[must_use]
    pub fn bloom_scratch_bytes(&self) -> usize {
        self.bloom_sums.as_ref().map_or(0, |sums| sums.bytes)
    }

    /// The bytes of the 3D tables the renderer keeps on the device between
    /// frames (FL-033): a buffer a table, which the next 3D frame writes its
    /// table over when it fits, and replaces with one a quarter larger than
    /// its table when it does not. They never shrink. Zero before a 3D
    /// frame.
    #[must_use]
    pub fn resident_table_bytes(&self) -> usize {
        self.resident_tables
            .iter()
            .flatten()
            .map(SharedBuffer::len_bytes)
            .sum()
    }

    /// The bytes the renderer keeps on the host between 3D frames for the
    /// next frame's triangle rows (FL-034): the last frame's rows, which a
    /// frame takes in place of allocating its own, so they are never held
    /// beside a frame's. A frame with more rows than they have room for, or
    /// fewer than half as many, lets them go and keeps its own instead. Zero
    /// before a 3D frame.
    #[must_use]
    pub fn spare_triangle_bytes(&self) -> usize {
        self.spare_triangles.capacity() * std::mem::size_of::<f32>()
    }

    /// Render the annex's linear-light Rgba16F comparison surface.
    pub fn render_raw(
        &mut self,
        plan: &RenderPlan,
        mono: &MonoTable,
        binning: &Binning,
        config: FrameConfig,
    ) -> Result<(FrameBuffer, MetalReport), MetalError> {
        let started = Instant::now();
        let job = FrameJob::for_metal(plan, mono, binning, config)?;
        let flat = FlatFrame::derive(&job)?;
        let raw_layout = config.layout()?;
        let (raw_reused, upload_bytes) = self.dispatch_raster(&flat, raw_layout.total_bytes())?;
        let mut frame = FrameBuffer::new(raw_layout);
        self.raw_surface
            .as_ref()
            .ok_or(MetalError::Layout("raw surface disappeared"))?
            .buffer
            .read_u8(frame.as_bytes_mut())?;
        let report = self.report(
            &self.raster,
            flat.tile().saturating_mul(flat.tile()),
            upload_bytes,
            frame.as_bytes().len(),
            raw_reused,
            false,
            started.elapsed(),
            PixelFormat::Rgba16F,
            None,
            None,
        );
        Ok((frame, report))
    }

    /// Render and transfer directly to Studio's tight RGBA8 payload.
    ///
    /// The linear half surface remains device-resident between raster and
    /// transfer; only the four-byte preview surface crosses to the host.
    pub fn render_rgba8(
        &mut self,
        plan: &RenderPlan,
        mono: &MonoTable,
        binning: &Binning,
        config: FrameConfig,
    ) -> Result<(FrameBuffer, MetalReport), MetalError> {
        let started = Instant::now();
        let dispatch = self.dispatch_rgba8_surface(plan, mono, binning, config)?;
        let frame = self.read_rgba8_surface()?;
        let report = self.report(
            &self.raster,
            dispatch.threads_per_threadgroup,
            dispatch.upload_bytes,
            frame.as_bytes().len(),
            dispatch.raw_surface_reused,
            dispatch.output_surface_reused,
            started.elapsed(),
            PixelFormat::Rgba8,
            None,
            None,
        );
        Ok((frame, report))
    }

    /// Render a prepared 3D painter sequence into its linear-light comparison
    /// surface.
    ///
    /// The annex accepts camera-clipped true/glow dots, Gouraud surfaces, and
    /// textured surfaces and images. All consume the exact triangle IR already
    /// prepared for [`ThreeDJob`]'s CPU executor; a frame's textures are uploaded
    /// once each as premultiplied linear `f32` texels and sampled as the CPU
    /// route samples them (bilinear, the material's wrap per axis, the dark
    /// texture's crossfade). The renderer keeps the last frame's texels on the
    /// device, and a frame sampling the same textures (equal content digests
    /// and sizes, in the same order) binds them instead of uploading them
    /// again ([`MetalRenderer::resident_texel_bytes`]). Retained vectors return
    /// a typed refusal so a preview owner can select its declared CPU fallback
    /// without mislabeling the bytes.
    pub fn render_three_d_raw(
        &mut self,
        job: &ThreeDJob<'_>,
    ) -> Result<(FrameBuffer, MetalReport), MetalError> {
        let started = Instant::now();
        let prepared = PreparedThreeDFrame::new(job, std::mem::take(&mut self.spare_triangles))?;
        let raw_layout = prepared.layout.clone();
        let upload = self.upload_three_d(&prepared)?;
        self.spare_triangles = prepared.into_rows();
        let dispatch = self.draw_three_d(&upload)?;
        let mut frame = FrameBuffer::new(raw_layout);
        self.raw_surface
            .as_ref()
            .ok_or(MetalError::Layout("raw surface disappeared"))?
            .buffer
            .read_u8(frame.as_bytes_mut())?;
        let mut report = self.report(
            &self.three_d,
            upload.tile.saturating_mul(upload.tile),
            dispatch.upload_bytes,
            frame.as_bytes().len(),
            dispatch.raw_reused,
            false,
            started.elapsed(),
            PixelFormat::Rgba16F,
            None,
            None,
        );
        report.prepare = Some(upload.prepare);
        report.device_seconds = Some(dispatch.device_seconds);
        Ok((frame, report))
    }

    /// Render a prepared dot/surface 3D frame and transfer it on-device to the
    /// tight RGBA8 Studio payload.
    pub fn render_three_d_rgba8(
        &mut self,
        job: &ThreeDJob<'_>,
    ) -> Result<(FrameBuffer, MetalReport), MetalError> {
        let started = Instant::now();
        let dispatch = self.dispatch_three_d_rgba8_surface(job)?;
        let frame = self.read_rgba8_surface()?;
        let mut report = self.report(
            &self.three_d,
            dispatch.threads_per_threadgroup,
            dispatch.upload_bytes,
            frame.as_bytes().len(),
            dispatch.raw_surface_reused,
            dispatch.output_surface_reused,
            started.elapsed(),
            PixelFormat::Rgba8,
            None,
            None,
        );
        report.prepare = dispatch.prepare;
        report.device_seconds = dispatch.device_seconds;
        Ok((frame, report))
    }

    fn dispatch_rgba8_surface(
        &mut self,
        plan: &RenderPlan,
        mono: &MonoTable,
        binning: &Binning,
        config: FrameConfig,
    ) -> Result<Rgba8SurfaceDispatch, MetalError> {
        let job = FrameJob::for_metal(plan, mono, binning, config)?;
        let flat = FlatFrame::derive(&job)?;
        let raw_layout = config.layout()?;
        let (raw_surface_reused, upload_bytes) =
            self.dispatch_raster(&flat, raw_layout.total_bytes())?;
        let (output_surface_reused, transfer_upload_bytes) =
            self.transfer_rgba8_surface(config.viewport.width, config.viewport.height)?;
        Ok(Rgba8SurfaceDispatch {
            width: config.viewport.width,
            height: config.viewport.height,
            threads_per_threadgroup: flat.tile().saturating_mul(flat.tile()),
            upload_bytes: upload_bytes
                .checked_add(transfer_upload_bytes)
                .ok_or(MetalError::SizeOverflow("frame upload count"))?,
            raw_surface_reused,
            output_surface_reused,
            prepare: None,
            device_seconds: None,
        })
    }

    fn dispatch_three_d_rgba8_surface(
        &mut self,
        job: &ThreeDJob<'_>,
    ) -> Result<Rgba8SurfaceDispatch, MetalError> {
        let prepared = PreparedThreeDFrame::new(job, std::mem::take(&mut self.spare_triangles))?;
        let upload = self.upload_three_d(&prepared)?;
        self.spare_triangles = prepared.into_rows();
        self.draw_three_d_rgba8_surface(&upload)
    }

    /// An uploaded 3D frame drawn ([`MetalRenderer::draw_three_d`]) and
    /// transferred on the device to the tight RGBA8 surface.
    fn draw_three_d_rgba8_surface(
        &mut self,
        upload: &ThreeDUpload,
    ) -> Result<Rgba8SurfaceDispatch, MetalError> {
        let dispatch = self.draw_three_d(upload)?;
        let [width, height] = upload.surface;
        let (output_surface_reused, transfer_upload_bytes) =
            self.transfer_rgba8_surface(width, height)?;
        Ok(Rgba8SurfaceDispatch {
            width,
            height,
            threads_per_threadgroup: upload.tile.saturating_mul(upload.tile),
            upload_bytes: dispatch
                .upload_bytes
                .checked_add(transfer_upload_bytes)
                .ok_or(MetalError::SizeOverflow("3D frame upload count"))?,
            raw_surface_reused: dispatch.raw_reused,
            output_surface_reused,
            prepare: Some(upload.prepare),
            device_seconds: Some(dispatch.device_seconds),
        })
    }

    /// Render and convert on-device to a negotiated NV12 layout.
    ///
    /// The layout's per-plane strides are honored exactly. Only the compact
    /// Y′CbCr allocation crosses to the host; the linear RGBA16F surface stays
    /// device-resident.
    #[allow(clippy::too_many_arguments)]
    pub fn render_nv12(
        &mut self,
        plan: &RenderPlan,
        mono: &MonoTable,
        binning: &Binning,
        config: FrameConfig,
        output_layout: FrameLayout,
        range: ColorRange,
        siting: ChromaSiting,
    ) -> Result<(FrameBuffer, MetalReport), MetalError> {
        self.render_yuv420(
            plan,
            mono,
            binning,
            config,
            output_layout,
            PixelFormat::Nv12,
            range,
            siting,
        )
    }

    /// Render and convert on-device to a negotiated P010 layout.
    ///
    /// Reel defines P010 as limited-range only. Full range is therefore a
    /// typed refusal before any raster work is submitted.
    #[allow(clippy::too_many_arguments)]
    pub fn render_p010(
        &mut self,
        plan: &RenderPlan,
        mono: &MonoTable,
        binning: &Binning,
        config: FrameConfig,
        output_layout: FrameLayout,
        range: ColorRange,
        siting: ChromaSiting,
    ) -> Result<(FrameBuffer, MetalReport), MetalError> {
        self.render_yuv420(
            plan,
            mono,
            binning,
            config,
            output_layout,
            PixelFormat::P010,
            range,
            siting,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_yuv420(
        &mut self,
        plan: &RenderPlan,
        mono: &MonoTable,
        binning: &Binning,
        config: FrameConfig,
        output_layout: FrameLayout,
        expected_format: PixelFormat,
        range: ColorRange,
        siting: ChromaSiting,
    ) -> Result<(FrameBuffer, MetalReport), MetalError> {
        validate_yuv_output(&output_layout, config, expected_format, range)?;

        let started = Instant::now();
        let job = FrameJob::for_metal(plan, mono, binning, config)?;
        let flat = FlatFrame::derive(&job)?;
        let raw_layout = config.layout()?;
        let (raw_reused, upload_bytes) = self.dispatch_raster(&flat, raw_layout.total_bytes())?;
        let output_reused =
            ensure_output_surface(self.gateway, &mut self.output_surface, &output_layout)?;

        let sample_size = output_layout.format().sample_size();
        let transfer_params = [
            output_layout.width(),
            output_layout.height(),
            checked_u32(output_layout.stride(0) / sample_size, "YUV luma stride")?,
            checked_u32(output_layout.stride(1) / sample_size, "YUV chroma stride")?,
            checked_u32(
                output_layout.plane_offset(1) / sample_size,
                "YUV chroma offset",
            )?,
            color_range_code(range),
            chroma_siting_code(siting),
        ];
        let params = self.gateway.buffer_u32(&transfer_params)?;
        let quad_width = output_layout.width() as usize / 2;
        let quad_height = output_layout.height() as usize / 2;
        let groups_x = quad_width.div_ceil(TRANSFER_TILE);
        let groups_y = quad_height.div_ceil(TRANSFER_TILE);
        let group_count = groups_x
            .checked_mul(groups_y)
            .ok_or(MetalError::SizeOverflow("YUV transfer group count"))?;
        let (pipeline, kernel) = match expected_format {
            PixelFormat::Nv12 => (&self.nv12, NV12_KERNEL),
            PixelFormat::P010 => (&self.p010, P010_KERNEL),
            _ => return Err(MetalError::Layout("non-YUV transfer pipeline selected")),
        };
        validate_threadgroup(pipeline, kernel, TRANSFER_TILE, TRANSFER_TILE)?;
        let status =
            self.gateway
                .buffer_zeroed(checked_bytes(group_count, 4, "YUV transfer status")?)?;
        self.gateway.dispatch(
            pipeline,
            &[
                &params,
                &self
                    .raw_surface
                    .as_ref()
                    .ok_or(MetalError::Layout("raw surface disappeared"))?
                    .buffer,
                &self.transfer_table,
                &self
                    .output_surface
                    .as_ref()
                    .ok_or(MetalError::Layout("YUV surface disappeared"))?
                    .buffer,
                &status,
            ],
            Grid::grid_2d(groups_x, groups_y, TRANSFER_TILE, TRANSFER_TILE),
        )?;
        verify_status(&status, group_count, kernel)?;

        let mut frame = FrameBuffer::new(output_layout);
        self.output_surface
            .as_ref()
            .ok_or(MetalError::Layout("YUV surface disappeared"))?
            .buffer
            .read_u8(frame.as_bytes_mut())?;
        let report = self.report(
            &self.raster,
            flat.tile().saturating_mul(flat.tile()),
            upload_bytes
                .checked_add(std::mem::size_of_val(&transfer_params))
                .ok_or(MetalError::SizeOverflow("frame upload count"))?,
            frame.as_bytes().len(),
            raw_reused,
            output_reused,
            started.elapsed(),
            expected_format,
            Some(range),
            Some(siting),
        );
        Ok((frame, report))
    }

    fn dispatch_raster(
        &mut self,
        flat: &FlatFrame,
        raw_bytes: usize,
    ) -> Result<(bool, usize), MetalError> {
        let raw_reused = ensure_surface(self.gateway, &mut self.raw_surface, raw_bytes)?;
        let params_u32 = self.gateway.buffer_u32(&flat.params_u32)?;
        let params_f32 = self.gateway.buffer_f32(&flat.params_f32)?;
        let segments = self.gateway.buffer_f32(nonempty_f32(&flat.segments))?;
        let pieces = self.gateway.buffer_f32(nonempty_f32(&flat.pieces))?;
        let joins = self.gateway.buffer_f32(nonempty_f32(&flat.joins))?;
        let stations = self.gateway.buffer_f32(nonempty_f32(&flat.stations))?;
        let draw_u32 = self.gateway.buffer_u32(nonempty_u32(&flat.draw_u32))?;
        let draw_f32 = self.gateway.buffer_f32(nonempty_f32(&flat.draw_f32))?;
        let styles = self.gateway.buffer_f32(nonempty_f32(&flat.styles))?;
        let tile_offsets = self.gateway.buffer_u32(&flat.tile_offsets)?;
        let tile_draws = self.gateway.buffer_u32(nonempty_u32(&flat.tile_draws))?;
        let tile_flags = self.gateway.buffer_u32(nonempty_u32(&flat.tile_flags))?;
        let group_count = flat
            .cols()
            .checked_mul(flat.rows())
            .ok_or(MetalError::SizeOverflow("raster group count"))?;
        let status = self
            .gateway
            .buffer_zeroed(checked_bytes(group_count, 4, "raster status")?)?;

        let tile = flat.tile();
        validate_threadgroup(&self.raster, RASTER_KERNEL, tile, tile)?;
        self.gateway.dispatch(
            &self.raster,
            &[
                &params_u32,
                &params_f32,
                &segments,
                &pieces,
                &joins,
                &stations,
                &draw_u32,
                &draw_f32,
                &styles,
                &tile_offsets,
                &tile_draws,
                &tile_flags,
                &self
                    .raw_surface
                    .as_ref()
                    .ok_or(MetalError::Layout("raw surface disappeared"))?
                    .buffer,
                &status,
            ],
            Grid::grid_2d(flat.cols(), flat.rows(), tile, tile),
        )?;
        verify_status(&status, group_count, RASTER_KERNEL)?;
        Ok((raw_reused, flat.upload_bytes()?))
    }

    /// A derived 3D frame uploaded and drawn ([`MetalRenderer::upload_three_d`],
    /// [`MetalRenderer::draw_three_d`]).
    #[cfg(test)]
    fn dispatch_three_d(
        &mut self,
        flat: &FlatThreeDFrame,
        raw_bytes: usize,
    ) -> Result<ThreeDDispatch, MetalError> {
        let upload = self.upload_three_d_tables(flat, raw_bytes, Duration::ZERO)?;
        self.draw_three_d(&upload)
    }

    /// Copy a prepared 3D frame's tables and texels to the device
    /// ([`MetalRenderer::upload_three_d_tables`]).
    fn upload_three_d(
        &mut self,
        prepared: &PreparedThreeDFrame<'_>,
    ) -> Result<ThreeDUpload, MetalError> {
        self.upload_three_d_tables(
            &prepared.flat,
            prepared.layout.total_bytes(),
            prepared.prepare,
        )
    }

    /// Copy a 3D frame's tables and texels to the device, into the buffers
    /// the renderer keeps between frames, and make its raw surface of
    /// `raw_bytes`: what the frame's device work needs, none of it borrowed
    /// from the frame, so the next frame can be prepared while this one is
    /// drawn (FL-034).
    fn upload_three_d_tables(
        &mut self,
        flat: &FlatThreeDFrame,
        raw_bytes: usize,
        prepare: Duration,
    ) -> Result<ThreeDUpload, MetalError> {
        let raw_reused = ensure_surface(self.gateway, &mut self.raw_surface, raw_bytes)?;
        // The kernel reads a table only through the frame's validated counts
        // and offsets, never past its end, so what a kept buffer holds
        // beyond it is never read.
        let tables = [
            Table::U32(&flat.params_u32),
            Table::F32(&flat.params_f32),
            Table::F32(nonempty_f32(&flat.triangles)),
            Table::U32(nonempty_u32(&flat.draw_u32)),
            Table::F32(nonempty_f32(&flat.draw_f32)),
            Table::U32(&flat.tile_offsets),
            Table::U32(nonempty_u32(&flat.tile_draws)),
            Table::U32(&flat.command_triangles),
            Table::U32(nonempty_u32(&flat.tile_triangles)),
            Table::U32(nonempty_u32(&flat.texture_u32)),
            Table::U32(nonempty_u32(&flat.triangle_slabs)),
        ];
        for (slot, table) in self.resident_tables.iter_mut().zip(tables) {
            reside_table(self.gateway, slot, table)?;
        }
        let texels_kept = self.reside_texels(flat)?;
        Ok(ThreeDUpload {
            raw_reused,
            upload_bytes: flat.upload_bytes(texels_kept)?,
            cols: flat.cols(),
            rows: flat.rows(),
            tile: flat.tile(),
            surface: [flat.params_u32[0], flat.params_u32[1]],
            bloom: flat.bloom.clone(),
            prepare,
        })
    }

    /// Draw an uploaded 3D frame into the raw surface: its raster kernel in
    /// one command buffer, waited for and checked, then its bloom.
    fn draw_three_d(&mut self, upload: &ThreeDUpload) -> Result<ThreeDDispatch, MetalError> {
        let table = |index: usize| {
            self.resident_tables[index]
                .as_ref()
                .ok_or(MetalError::Layout("resident 3D table disappeared"))
        };
        let [
            params_u32,
            params_f32,
            triangles,
            draw_u32,
            draw_f32,
            tile_offsets,
            tile_draws,
            command_triangles,
            tile_triangles,
            texture_u32,
            triangle_slabs,
        ] = [
            table(0)?,
            table(1)?,
            table(2)?,
            table(3)?,
            table(4)?,
            table(5)?,
            table(6)?,
            table(7)?,
            table(8)?,
            table(9)?,
            table(10)?,
        ];
        let texels = &self
            .resident_texels
            .as_ref()
            .ok_or(MetalError::Layout("resident texels disappeared"))?
            .buffer;
        let group_count = upload
            .cols
            .checked_mul(upload.rows)
            .ok_or(MetalError::SizeOverflow("3D raster group count"))?;
        let mut status =
            self.gateway
                .buffer_zeroed(checked_bytes(group_count, 4, "3D raster status")?)?;

        let tile = upload.tile;
        validate_threadgroup(&self.three_d, THREE_D_KERNEL, tile, tile)?;
        // One kernel in one command buffer, waited for, as a plain dispatch
        // runs it; the batch also reports the device's time for it.
        let surface = &mut self
            .raw_surface
            .as_mut()
            .ok_or(MetalError::Layout("raw surface disappeared"))?
            .buffer;
        let mut batch = self.gateway.batch();
        let inputs = [
            params_u32,
            params_f32,
            triangles,
            draw_u32,
            draw_f32,
            tile_offsets,
            tile_draws,
        ]
        .map(|buffer| batch.input(buffer).read());
        let (surface_out, status_out) = (batch.output(surface), batch.output(&mut status));
        let later = [
            command_triangles,
            tile_triangles,
            texture_u32,
            texels,
            triangle_slabs,
        ]
        .map(|buffer| batch.input(buffer).read());
        let mut arguments = inputs.to_vec();
        arguments.extend([surface_out.write(), status_out.write()]);
        arguments.extend(later);
        batch.dispatch(
            &self.three_d,
            &arguments,
            Grid::grid_2d(upload.cols, upload.rows, tile, tile),
        )?;
        let mut device_seconds = batch.submit()?.device_seconds;
        verify_status(&status, group_count, THREE_D_KERNEL)?;
        let mut upload_bytes = upload.upload_bytes;
        if let Some(bloom) = &upload.bloom {
            let [width, height] = upload.surface;
            let (bloom_bytes, bloom_seconds) = self.bloom_raw_surface(width, height, bloom)?;
            upload_bytes = upload_bytes
                .checked_add(bloom_bytes)
                .ok_or(MetalError::SizeOverflow("3D frame upload count"))?;
            device_seconds += bloom_seconds;
        }
        Ok(ThreeDDispatch {
            raw_reused: upload.raw_reused,
            upload_bytes,
            device_seconds,
        })
    }

    /// Bloom the raw surface in place ([`Bloom`]), in bands of
    /// `bloom_band_rows` as the CPU route does: for each band, the row sums
    /// of the rows it reaches that have none yet into the kept ring, then
    /// the column pass and the mix back into the band's rows. Every kernel
    /// runs the CPU route's arithmetic in its order, all in one command
    /// buffer, in order. Returns the bytes of the bloom's new input buffers
    /// (each band's sizes, the taps and the mix) and the device's time for
    /// the command buffer, in seconds.
    fn bloom_raw_surface(
        &mut self,
        width: u32,
        height: u32,
        bloom: &Bloom,
    ) -> Result<(usize, f64), MetalError> {
        let radius =
            u32::try_from(bloom.radius()).map_err(|_| MetalError::SizeOverflow("bloom radius"))?;
        let band = self.bloom_band_rows.max(1);
        let ring = crate::bloom::ring_rows(height, band, bloom.radius());
        let ring_bytes = checked_bytes(
            usize::try_from(u64::from(width) * u64::from(ring))
                .map_err(|_| MetalError::SizeOverflow("bloom row sums"))?,
            BLOOM_SCRATCH_BYTES_PER_PIXEL as usize,
            "bloom row sums",
        )?;
        ensure_surface(self.gateway, &mut self.bloom_sums, ring_bytes)?;
        // Each band: width, height, radius, ring rows; the rows whose sums
        // are taken (first, count, first status word); the band's rows
        // (first, count, first status word).
        let groups_x = (width as usize).div_ceil(TRANSFER_TILE);
        let groups_of = |rows: u32| groups_x * (rows as usize).div_ceil(TRANSFER_TILE);
        let status_word = |groups: usize| {
            u32::try_from(groups).map_err(|_| MetalError::SizeOverflow("bloom status"))
        };
        let mut bands: Vec<[u32; 10]> = Vec::new();
        let (mut summed, mut first, mut groups) = (0_u32, 0_u32, 0_usize);
        while first < height {
            let last = height.min(first.saturating_add(band));
            let ahead = height.min(last.saturating_add(radius));
            let summing = ahead.saturating_sub(summed);
            let rows_status = status_word(groups)?;
            groups += groups_of(summing);
            let band_status = status_word(groups)?;
            groups += groups_of(last - first);
            bands.push([
                width,
                height,
                radius,
                ring,
                summed,
                summing,
                rows_status,
                first,
                last - first,
                band_status,
            ]);
            summed = summed.max(ahead);
            first = last;
        }
        let mix = [bloom.keep(), bloom.strength()];
        let gateway = self.gateway;
        let params = bands
            .iter()
            .map(|sizes| gateway.buffer_u32(sizes))
            .collect::<Result<Vec<_>, _>>()?;
        let taps = gateway.buffer_f32(bloom.taps())?;
        let mix_buffer = gateway.buffer_f32(&mix)?;
        let mut status = gateway.buffer_zeroed(checked_bytes(groups, 4, "bloom status")?)?;
        for (pipeline, name) in [
            (&self.bloom_rows, BLOOM_ROWS_KERNEL),
            (&self.bloom_columns, BLOOM_COLUMNS_KERNEL),
        ] {
            validate_threadgroup(pipeline, name, TRANSFER_TILE, TRANSFER_TILE)?;
        }
        let surface = &mut self
            .raw_surface
            .as_mut()
            .ok_or(MetalError::Layout("raw surface disappeared"))?
            .buffer;
        let sums = &mut self
            .bloom_sums
            .as_mut()
            .ok_or(MetalError::Layout("bloom row sums disappeared"))?
            .buffer;
        let mut batch = gateway.batch();
        let (surface, sums, status_out) = (
            batch.output(surface),
            batch.output(sums),
            batch.output(&mut status),
        );
        let (taps_in, mix_in) = (batch.input(&taps), batch.input(&mix_buffer));
        let grid = |rows: u32| {
            Grid::grid_2d(
                groups_x,
                (rows as usize).div_ceil(TRANSFER_TILE),
                TRANSFER_TILE,
                TRANSFER_TILE,
            )
        };
        for (sizes, buffer) in bands.iter().zip(&params) {
            let sizes_in = batch.input(buffer);
            if sizes[5] > 0 {
                batch.dispatch(
                    &self.bloom_rows,
                    &[
                        sizes_in.read(),
                        taps_in.read(),
                        surface.read(),
                        sums.write(),
                        status_out.write(),
                    ],
                    grid(sizes[5]),
                )?;
            }
            batch.dispatch(
                &self.bloom_columns,
                &[
                    sizes_in.read(),
                    taps_in.read(),
                    mix_in.read(),
                    sums.read(),
                    surface.write(),
                    status_out.write(),
                ],
                grid(sizes[8]),
            )?;
        }
        let device_seconds = batch.submit()?.device_seconds;
        verify_status(&status, groups, BLOOM_KERNELS)?;
        Ok((
            std::mem::size_of_val(bands.as_slice())
                + std::mem::size_of_val(bloom.taps())
                + std::mem::size_of_val(&mix),
            device_seconds,
        ))
    }

    /// Put the frame's texels on the device (FL-033): the last 3D frame's
    /// buffer when the frame samples the same textures (equal digests and
    /// sizes, in the same order), else a new buffer in its place. The old
    /// buffer is dropped before the new one is made, so the renderer never
    /// holds two. Returns whether the last frame's buffer was kept.
    fn reside_texels(&mut self, flat: &FlatThreeDFrame<'_>) -> Result<bool, MetalError> {
        let key = flat.texel_key();
        if self
            .resident_texels
            .as_ref()
            .is_some_and(|resident| resident.key == key)
        {
            return Ok(true);
        }
        self.resident_texels = None;
        let texels = flat.texels()?;
        let buffer = self.gateway.buffer_f32(nonempty_f32(&texels))?;
        self.resident_texels = Some(ResidentTexels {
            key,
            buffer,
            bytes: checked_bytes(texels.len(), 4, "3D texel bytes")?,
        });
        Ok(false)
    }

    fn transfer_rgba8_surface(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<(bool, usize), MetalError> {
        let output_layout = FrameLayout::tight(PixelFormat::Rgba8, width, height)?;
        let output_reused =
            ensure_output_surface(self.gateway, &mut self.output_surface, &output_layout)?;
        let transfer_params = [
            width,
            height,
            u32::try_from(output_layout.stride(0))
                .map_err(|_| MetalError::SizeOverflow("RGBA8 stride"))?,
        ];
        let params = self.gateway.buffer_u32(&transfer_params)?;
        let groups_x = (width as usize).div_ceil(TRANSFER_TILE);
        let groups_y = (height as usize).div_ceil(TRANSFER_TILE);
        let group_count = groups_x
            .checked_mul(groups_y)
            .ok_or(MetalError::SizeOverflow("transfer group count"))?;
        validate_threadgroup(&self.rgba8, RGBA8_KERNEL, TRANSFER_TILE, TRANSFER_TILE)?;
        let status =
            self.gateway
                .buffer_zeroed(checked_bytes(group_count, 4, "transfer status")?)?;
        self.gateway.dispatch(
            &self.rgba8,
            &[
                &params,
                &self
                    .raw_surface
                    .as_ref()
                    .ok_or(MetalError::Layout("raw surface disappeared"))?
                    .buffer,
                &self.transfer_table,
                &self
                    .output_surface
                    .as_ref()
                    .ok_or(MetalError::Layout("RGBA8 surface disappeared"))?
                    .buffer,
                &status,
            ],
            Grid::grid_2d(groups_x, groups_y, TRANSFER_TILE, TRANSFER_TILE),
        )?;
        verify_status(&status, group_count, RGBA8_KERNEL)?;

        Ok((output_reused, std::mem::size_of_val(&transfer_params)))
    }

    fn read_rgba8_surface(&self) -> Result<FrameBuffer, MetalError> {
        let surface = self
            .output_surface
            .as_ref()
            .ok_or(MetalError::Layout("RGBA8 surface disappeared"))?;
        let mut frame = FrameBuffer::new(surface.layout.clone());
        surface.buffer.read_u8(frame.as_bytes_mut())?;
        Ok(frame)
    }

    #[allow(clippy::too_many_arguments)]
    fn report(
        &self,
        pipeline: &Pipeline,
        threads_per_threadgroup: usize,
        upload_bytes: usize,
        readback_bytes: usize,
        raw_surface_reused: bool,
        output_surface_reused: bool,
        elapsed: Duration,
        output_format: PixelFormat,
        color_range: Option<ColorRange>,
        chroma_siting: Option<ChromaSiting>,
    ) -> MetalReport {
        MetalReport {
            identity: EngineIdentity::metal(),
            device: self.device.clone(),
            unified_memory: self.unified_memory,
            math_mode: "safe",
            kernel_digest: self.kernel_digest,
            transfer_table_digest: self.transfer_table_digest,
            threads_per_threadgroup,
            max_threads_per_threadgroup: pipeline.max_threads_per_threadgroup(),
            thread_execution_width: pipeline.thread_execution_width(),
            upload_bytes,
            readback_bytes,
            raw_surface_reused,
            output_surface_reused,
            elapsed,
            prepare: None,
            device_seconds: None,
            output_format,
            color_range,
            chroma_siting,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Rgba8SurfaceDispatch {
    width: u32,
    height: u32,
    threads_per_threadgroup: usize,
    upload_bytes: usize,
    raw_surface_reused: bool,
    output_surface_reused: bool,
    /// The 3D route's derivation time ([`MetalReport::prepare`]).
    prepare: Option<Duration>,
    /// The 3D route's device time ([`MetalReport::device_seconds`]).
    device_seconds: Option<f64>,
}

/// What [`MetalRenderer::dispatch_three_d`] did: whether it reused the raw
/// surface, the bytes it copied to the device, and the device's time for the
/// raster kernel and the bloom ([`MetalReport::device_seconds`]).
#[derive(Debug, Clone, Copy)]
struct ThreeDDispatch {
    raw_reused: bool,
    upload_bytes: usize,
    device_seconds: f64,
}

/// What [`MetalRenderer::upload_three_d_tables`] left for the frame's device
/// work: whether it reused the raw surface, the bytes it copied, the raster
/// grid, the surface's size, the bloom, and how long the frame took to
/// prepare. It borrows nothing of the frame.
#[derive(Debug, Clone)]
struct ThreeDUpload {
    raw_reused: bool,
    upload_bytes: usize,
    cols: usize,
    rows: usize,
    tile: usize,
    surface: [u32; 2],
    bloom: Option<Bloom>,
    prepare: Duration,
}

/// A 3D frame prepared on the host for the Metal route (FL-034): every table
/// [`MetalRenderer::render_three_d_rgba8`] derives from a job, before any of
/// it reaches the device. Preparing needs no renderer, so a caller can
/// prepare the next frame while a [`ThreeDPipeline`] draws this one.
pub struct PreparedThreeDFrame<'a> {
    flat: FlatThreeDFrame<'a>,
    layout: FrameLayout,
    prepare: Duration,
}

impl fmt::Debug for PreparedThreeDFrame<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedThreeDFrame")
            .field("width", &self.layout.width())
            .field("height", &self.layout.height())
            .field("triangle_scalars", &self.flat.triangles.len())
            .field("prepare", &self.prepare)
            .finish_non_exhaustive()
    }
}

impl<'a> PreparedThreeDFrame<'a> {
    /// Prepare `job`'s frame on its preparation threads
    /// ([`ThreeDJob::preparation_threads`]), its triangle rows written over
    /// `rows`, an earlier frame's ([`PreparedThreeDFrame::into_rows`]; empty
    /// for none): the tables, and any refusal, of the frame
    /// [`MetalRenderer::render_three_d_rgba8`] derives from `job`.
    ///
    /// # Errors
    /// The refusals of [`MetalRenderer::render_three_d_rgba8`] that come
    /// before the device: a primitive the route does not draw, a frame past
    /// the job's limits, a non-finite value, an unsupported sample grid.
    pub fn new(job: &ThreeDJob<'a>, rows: Vec<f32>) -> Result<Self, MetalError> {
        let started = Instant::now();
        let flat = FlatThreeDFrame::derive_reusing(job, rows)?;
        let prepare = started.elapsed();
        let layout = job.layout()?;
        Ok(Self {
            flat,
            layout,
            prepare,
        })
    }

    /// How long preparing it took ([`MetalReport::prepare`]).
    #[must_use]
    pub const fn prepare_time(&self) -> Duration {
        self.prepare
    }

    /// The bytes its triangle rows hold, which
    /// [`PreparedThreeDFrame::into_rows`] hands on.
    #[must_use]
    pub fn row_bytes(&self) -> usize {
        self.flat.triangles.capacity() * std::mem::size_of::<f32>()
    }

    /// Its triangle rows, for a later frame to write over
    /// ([`PreparedThreeDFrame::new`]).
    #[must_use]
    pub fn into_rows(self) -> Vec<f32> {
        self.flat.triangles
    }
}

/// A [`MetalRenderer`] that draws one 3D frame at a time on a thread of its
/// own (FL-034), so its caller can prepare the next frame
/// ([`PreparedThreeDFrame::new`]) while the device draws this one.
///
/// [`ThreeDPipeline::submit_rgba8`] copies a prepared frame's tables to the
/// device on the calling thread and lends the renderer to a thread that
/// draws it, transfers it to RGBA8 and reads it back, each step waited for
/// as [`MetalRenderer::render_three_d_rgba8`] waits for it;
/// [`ThreeDPipeline::collect_rgba8`] waits for that thread and takes the
/// renderer back. The bytes and reports are those of
/// [`MetalRenderer::render_three_d_rgba8`] on the same frames in the same
/// order. A frame is in flight from its submission to its collection, and
/// while one is, the pipeline refuses another and lends out no renderer.
/// Dropping the pipeline waits for a frame in flight and drops it, so the
/// drawing thread never outlives the pipeline, nor the renderer with it.
pub struct ThreeDPipeline {
    state: PipelineState,
}

/// Where a [`ThreeDPipeline`]'s renderer is.
enum PipelineState {
    /// Here, with no frame in flight.
    Idle(Box<MetalRenderer>),
    /// Lent to the thread drawing a frame uploaded in `upload`.
    Drawing {
        thread: std::thread::JoinHandle<Option<DrawnFrame>>,
        upload: Duration,
    },
    /// Back from a frame drawn on the calling thread, because its thread
    /// could not start, its frame not yet collected.
    Drawn {
        drawing: DrawnFrame,
        upload: Duration,
    },
    /// Lost with a thread that panicked.
    Lost,
}

/// A renderer and the frame it drew: its RGBA8 surface's dispatch, its
/// bytes when read back, and how long the drawing took.
type DrawnFrame = (
    Box<MetalRenderer>,
    Result<(Rgba8SurfaceDispatch, Option<FrameBuffer>, Duration), MetalError>,
);

impl fmt::Debug for ThreeDPipeline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match &self.state {
            PipelineState::Idle(_) => "idle",
            PipelineState::Drawing { .. } => "drawing",
            PipelineState::Drawn { .. } => "drawn",
            PipelineState::Lost => "lost",
        };
        let mut out = f.debug_struct("ThreeDPipeline");
        out.field("state", &state);
        if let PipelineState::Idle(renderer) = &self.state {
            out.field("renderer", renderer);
        }
        out.finish()
    }
}

impl Drop for ThreeDPipeline {
    fn drop(&mut self) {
        if let PipelineState::Drawing { thread, .. } =
            std::mem::replace(&mut self.state, PipelineState::Lost)
        {
            // The frame, its refusal and any panic of its thread go with
            // the pipeline; a panic is not resumed in a drop.
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only: refuse the drawing thread, so the calling thread draws.
    static PIPELINE_THREAD_REFUSED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

impl ThreeDPipeline {
    /// A pipeline drawing with `renderer`.
    #[must_use]
    pub fn new(renderer: MetalRenderer) -> Self {
        Self {
            state: PipelineState::Idle(Box::new(renderer)),
        }
    }

    /// Whether a frame is in flight: submitted and not yet collected.
    #[must_use]
    pub const fn in_flight(&self) -> bool {
        matches!(
            self.state,
            PipelineState::Drawing { .. } | PipelineState::Drawn { .. }
        )
    }

    /// The renderer, while no frame is in flight.
    ///
    /// # Errors
    /// [`MetalError::Pipeline`] while a frame is in flight, or once the
    /// renderer is lost.
    pub fn renderer(&self) -> Result<&MetalRenderer, MetalError> {
        match &self.state {
            PipelineState::Idle(renderer) => Ok(renderer),
            PipelineState::Drawing { .. } | PipelineState::Drawn { .. } => {
                Err(MetalError::Pipeline("a 3D frame is in flight"))
            }
            PipelineState::Lost => Err(MetalError::Pipeline("the renderer was lost")),
        }
    }

    /// The renderer, while no frame is in flight.
    ///
    /// # Errors
    /// As [`ThreeDPipeline::renderer`].
    pub fn renderer_mut(&mut self) -> Result<&mut MetalRenderer, MetalError> {
        match &mut self.state {
            PipelineState::Idle(renderer) => Ok(renderer),
            PipelineState::Drawing { .. } | PipelineState::Drawn { .. } => {
                Err(MetalError::Pipeline("a 3D frame is in flight"))
            }
            PipelineState::Lost => Err(MetalError::Pipeline("the renderer was lost")),
        }
    }

    /// Copy `prepared`'s tables and texels to the device on this thread and
    /// draw it on another: raster, bloom, the RGBA8 transfer and its
    /// readback. When that thread cannot start, this thread draws it before
    /// returning. Collect it with [`ThreeDPipeline::collect_rgba8`];
    /// `prepared` may be dropped, or its rows taken
    /// ([`PreparedThreeDFrame::into_rows`]), once this returns.
    ///
    /// # Errors
    /// [`MetalError::Pipeline`] while a frame is in flight or once the
    /// renderer is lost; the upload's refusals, with nothing in flight.
    pub fn submit_rgba8(&mut self, prepared: &PreparedThreeDFrame<'_>) -> Result<(), MetalError> {
        self.submit(prepared, true)
    }

    /// Wait for the frame in flight and take the renderer back: the frame's
    /// RGBA8 bytes and report, or its device work's refusal. `None` with no
    /// frame in flight. The report's elapsed time is the frame's work
    /// (preparing, uploading and drawing), not the time it waited to be
    /// collected.
    ///
    /// # Errors
    /// The refusals of the frame's device work, after which the renderer is
    /// back and idle; [`MetalError::Pipeline`] once the renderer is lost.
    ///
    /// # Panics
    /// Resumes the drawing thread's panic, after which the renderer is lost.
    pub fn collect_rgba8(&mut self) -> Result<Option<(FrameBuffer, MetalReport)>, MetalError> {
        let Some((renderer, dispatch, frame, elapsed)) = self.collect()? else {
            return Ok(None);
        };
        let frame = frame.ok_or(MetalError::Pipeline("the frame was not read back"))?;
        let mut report = renderer.report(
            &renderer.three_d,
            dispatch.threads_per_threadgroup,
            dispatch.upload_bytes,
            frame.as_bytes().len(),
            dispatch.raw_surface_reused,
            dispatch.output_surface_reused,
            elapsed,
            PixelFormat::Rgba8,
            None,
            None,
        );
        report.prepare = dispatch.prepare;
        report.device_seconds = dispatch.device_seconds;
        Ok(Some((frame, report)))
    }

    /// Wait for a frame in flight, if any, and hand back the renderer.
    ///
    /// # Errors
    /// [`MetalError::Pipeline`] once the renderer is lost. A frame in
    /// flight is dropped, its refusal with it.
    ///
    /// # Panics
    /// Resumes the drawing thread's panic.
    pub fn into_renderer(mut self) -> Result<MetalRenderer, MetalError> {
        // The frame's bytes and refusal are dropped with it.
        let _ = self.collect();
        match std::mem::replace(&mut self.state, PipelineState::Lost) {
            PipelineState::Idle(renderer) => Ok(*renderer),
            PipelineState::Drawing { .. } | PipelineState::Drawn { .. } | PipelineState::Lost => {
                Err(MetalError::Pipeline("the renderer was lost"))
            }
        }
    }

    /// Upload `prepared` here and draw it on a thread of its own, read
    /// back when `readback`.
    fn submit(
        &mut self,
        prepared: &PreparedThreeDFrame<'_>,
        readback: bool,
    ) -> Result<(), MetalError> {
        let mut renderer = match std::mem::replace(&mut self.state, PipelineState::Lost) {
            PipelineState::Idle(renderer) => renderer,
            other => {
                let error = match &other {
                    PipelineState::Lost => "the renderer was lost",
                    _ => "a 3D frame is already in flight",
                };
                self.state = other;
                return Err(MetalError::Pipeline(error));
            }
        };
        let started = Instant::now();
        let upload = match renderer.upload_three_d(prepared) {
            Ok(upload) => upload,
            Err(error) => {
                self.state = PipelineState::Idle(renderer);
                return Err(error);
            }
        };
        let upload_time = started.elapsed();
        // The renderer and its frame wait here for the thread to take them,
        // so a thread that cannot start leaves them to this one.
        let work = std::sync::Arc::new(std::sync::Mutex::new(Some((renderer, upload))));
        let theirs = std::sync::Arc::clone(&work);
        #[cfg(test)]
        let refused = PIPELINE_THREAD_REFUSED.get();
        #[cfg(not(test))]
        let refused = false;
        let thread = if refused {
            None
        } else {
            std::thread::Builder::new()
                .name("fmn 3D frame".to_owned())
                .spawn(move || {
                    let (renderer, upload) = theirs.lock().ok()?.take()?;
                    Some(draw_on(renderer, &upload, readback))
                })
                .ok()
        };
        self.state = match thread {
            Some(thread) => PipelineState::Drawing {
                thread,
                upload: upload_time,
            },
            None => {
                let taken = work.lock().ok().and_then(|mut slot| slot.take());
                let Some((renderer, upload)) = taken else {
                    return Err(MetalError::Pipeline("the renderer was lost"));
                };
                PipelineState::Drawn {
                    drawing: draw_on(renderer, &upload, readback),
                    upload: upload_time,
                }
            }
        };
        Ok(())
    }

    /// Wait for the frame in flight, if any, and take the renderer back:
    /// the renderer, the frame's dispatch, its bytes when read back, and
    /// its work's time.
    #[allow(clippy::type_complexity)]
    fn collect(
        &mut self,
    ) -> Result<
        Option<(
            &MetalRenderer,
            Rgba8SurfaceDispatch,
            Option<FrameBuffer>,
            Duration,
        )>,
        MetalError,
    > {
        let (renderer, drawn, upload) =
            match std::mem::replace(&mut self.state, PipelineState::Lost) {
                PipelineState::Idle(renderer) => {
                    self.state = PipelineState::Idle(renderer);
                    return Ok(None);
                }
                PipelineState::Lost => {
                    return Err(MetalError::Pipeline("the renderer was lost"));
                }
                PipelineState::Drawn {
                    drawing: (renderer, drawn),
                    upload,
                } => (renderer, drawn, upload),
                PipelineState::Drawing { thread, upload } => match thread.join() {
                    Ok(Some((renderer, drawn))) => (renderer, drawn, upload),
                    Ok(None) => {
                        return Err(MetalError::Pipeline("the renderer was lost"));
                    }
                    Err(panic) => std::panic::resume_unwind(panic),
                },
            };
        self.state = PipelineState::Idle(renderer);
        let PipelineState::Idle(renderer) = &self.state else {
            return Err(MetalError::Pipeline("the renderer was lost"));
        };
        let (dispatch, frame, drawing) = drawn?;
        let elapsed = dispatch.prepare.unwrap_or_default() + upload + drawing;
        Ok(Some((renderer, dispatch, frame, elapsed)))
    }
}

/// Draw an uploaded 3D frame with `renderer` and transfer it to RGBA8, read
/// back when `readback`: the renderer, the dispatch, the bytes, and how
/// long it took.
fn draw_on(mut renderer: Box<MetalRenderer>, upload: &ThreeDUpload, readback: bool) -> DrawnFrame {
    let started = Instant::now();
    let drawn = renderer
        .draw_three_d_rgba8_surface(upload)
        .and_then(|dispatch| {
            let frame = if readback {
                Some(renderer.read_rgba8_surface()?)
            } else {
                None
            };
            Ok((dispatch, frame, started.elapsed()))
        });
    (renderer, drawn)
}

#[derive(Debug, Clone, Copy)]
enum NativeRenderPipeline {
    TwoD,
    ThreeD,
}

/// Lumen's main-thread native Metal preview surface.
///
/// This owner couples the renderer's lifetime-held RGBA8 [`SharedBuffer`] to
/// frankentorch's `CAMetalLayer` presenter. No frame-pixel readback occurs on
/// this path. Browser multipart-PNG and terminal protocols are separate,
/// CPU-visible stream consumers and are selected by `fmn-studio` only when
/// native presentation is unavailable or fails.
pub struct NativePreviewRenderer {
    /// The renderer, lent to a thread while a submitted 3D frame is drawn
    /// ([`NativePreviewRenderer::submit_three_d`]).
    pipeline: ThreeDPipeline,
    presenter: NativePresenter,
}

impl fmt::Debug for NativePreviewRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativePreviewRenderer")
            .field("renderer", &self.pipeline)
            .field("presentation", &self.presenter.pipeline_info())
            .field("closed", &self.presenter.is_closed())
            .finish()
    }
}

impl NativePreviewRenderer {
    /// Open Lumen and a native `CAMetalLayer` preview window.
    ///
    /// Frankentorch enforces the process-main-thread requirement and retains
    /// every AppKit, Objective-C, drawable, and command-buffer lifetime.
    pub fn new(
        width: u32,
        height: u32,
        title: impl Into<String>,
    ) -> Result<Self, NativePreviewError> {
        let config = PresentationConfig::new(width, height, title);
        config.validate()?;
        let renderer = MetalRenderer::new()?;
        let presenter = NativePresenter::open(&renderer.gateway, config)?;
        Ok(Self {
            pipeline: ThreeDPipeline::new(renderer),
            presenter,
        })
    }

    /// Fixed occupancy facts for the native drawable transfer pipeline.
    #[must_use]
    pub fn presentation_pipeline_info(&self) -> PresentationPipelineInfo {
        self.presenter.pipeline_info()
    }

    /// Whether the native window has completed teardown.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.presenter.is_closed()
    }

    /// Drain pending AppKit events and report the native surface state.
    /// Typed input stays queued for the next [`Self::poll_input`].
    pub fn poll_events(&mut self) -> Result<PresentationState, NativePreviewError> {
        self.presenter.poll_events().map_err(Into::into)
    }

    /// Drain pending AppKit events, append the typed native input queued
    /// since the last drain (pointer, buttons, scroll, keys, modifiers,
    /// focus, capture loss, resize) to `events` in delivery order, and
    /// report the native surface state.
    pub fn poll_input(
        &mut self,
        events: &mut Vec<InputEvent>,
    ) -> Result<PresentationState, NativePreviewError> {
        self.presenter.poll_input(events).map_err(Into::into)
    }

    /// Input events the presenter dropped because its bounded queue was
    /// full between polls.
    #[must_use]
    pub fn input_dropped(&self) -> u64 {
        self.presenter.input_dropped()
    }

    /// Current logical and drawable geometry of the native surface.
    pub fn surface_metrics(&self) -> Result<SurfaceMetrics, NativePreviewError> {
        self.presenter.surface_metrics().map_err(Into::into)
    }

    /// Let the user resize the native window. Render the next frame at the
    /// reported logical size to follow it.
    pub fn set_resizable(&mut self, resizable: bool) -> Result<(), NativePreviewError> {
        self.presenter.set_resizable(resizable).map_err(Into::into)
    }

    /// Choose how rendered frames map to the window. At
    /// [`PixelDensity::Backing`] presenting never resizes the window: render
    /// each frame at [`SurfaceMetrics::backing_size`] for one pixel per
    /// device pixel on a high-DPI screen.
    pub fn set_pixel_density(&mut self, density: PixelDensity) -> Result<(), NativePreviewError> {
        self.presenter
            .set_pixel_density(density)
            .map_err(Into::into)
    }

    /// How rendered frames map to the window.
    #[must_use]
    pub fn pixel_density(&self) -> PixelDensity {
        self.presenter.pixel_density()
    }

    /// Post one real AppKit event for this window into the application
    /// queue (test seam; see [`SyntheticInput`]).
    #[cfg(feature = "synthetic-input")]
    pub fn post_synthetic(&mut self, input: &SyntheticInput) -> Result<(), NativePreviewError> {
        self.presenter.post_synthetic(input).map_err(Into::into)
    }

    /// Render and present a 2D Studio frame without copying frame pixels back
    /// into host-owned memory.
    pub fn render(
        &mut self,
        plan: &RenderPlan,
        mono: &MonoTable,
        binning: &Binning,
        config: FrameConfig,
    ) -> Result<NativePreviewReport, NativePreviewError> {
        let started = Instant::now();
        let dispatch = self
            .pipeline
            .renderer_mut()?
            .dispatch_rgba8_surface(plan, mono, binning, config)?;
        self.present_dispatch(
            dispatch,
            NativeRenderPipeline::TwoD,
            started,
            Duration::ZERO,
        )
    }

    /// Render and present a prepared 3D Studio frame without frame-pixel
    /// readback.
    ///
    /// # Errors
    /// The renderer's and presenter's refusals; [`MetalError::Pipeline`]
    /// while a frame submitted with [`NativePreviewRenderer::submit_three_d`]
    /// is in flight.
    pub fn render_three_d(
        &mut self,
        job: &ThreeDJob<'_>,
    ) -> Result<NativePreviewReport, NativePreviewError> {
        let started = Instant::now();
        let dispatch = self
            .pipeline
            .renderer_mut()?
            .dispatch_three_d_rgba8_surface(job)?;
        self.present_dispatch(
            dispatch,
            NativeRenderPipeline::ThreeD,
            started,
            Duration::ZERO,
        )
    }

    /// Begin a prepared 3D frame (FL-034): copy its tables to the device on
    /// this thread and draw it, and transfer it to RGBA8, on another, so this
    /// thread can poll input and prepare the next frame meanwhile. Present it
    /// with [`NativePreviewRenderer::present_three_d`], on this thread. The
    /// frame presented is the one [`NativePreviewRenderer::render_three_d`]
    /// presents for the same job, byte for byte.
    ///
    /// # Errors
    /// [`MetalError::Pipeline`] while a frame is in flight; the upload's
    /// refusals, with nothing in flight.
    pub fn submit_three_d(
        &mut self,
        prepared: &PreparedThreeDFrame<'_>,
    ) -> Result<(), NativePreviewError> {
        self.pipeline.submit(prepared, false).map_err(Into::into)
    }

    /// Whether a frame submitted with [`NativePreviewRenderer::submit_three_d`]
    /// is still to be presented.
    #[must_use]
    pub const fn three_d_in_flight(&self) -> bool {
        self.pipeline.in_flight()
    }

    /// Wait for the frame in flight, if any, and present it: its report, as
    /// [`NativePreviewRenderer::render_three_d`]'s, its elapsed time the
    /// frame's work (preparing, uploading, drawing and presenting), not the
    /// time it waited. `None` with no frame in flight.
    ///
    /// # Errors
    /// The refusals of the frame's device work and of its presentation,
    /// after which no frame is in flight; [`MetalError::Pipeline`] once the
    /// renderer is lost.
    ///
    /// # Panics
    /// Resumes the drawing thread's panic, after which the renderer is lost.
    pub fn present_three_d(&mut self) -> Result<Option<NativePreviewReport>, NativePreviewError> {
        let Some((_, dispatch, _, work)) = self.pipeline.collect()? else {
            return Ok(None);
        };
        self.present_dispatch(dispatch, NativeRenderPipeline::ThreeD, Instant::now(), work)
            .map(Some)
    }

    /// Idempotently close the native preview surface.
    pub fn close(&mut self) -> Result<(), NativePreviewError> {
        self.presenter.close().map_err(Into::into)
    }

    /// Present the RGBA8 surface `dispatch` drew. The report's elapsed time
    /// is `before` and the time since `started`.
    fn present_dispatch(
        &mut self,
        dispatch: Rgba8SurfaceDispatch,
        pipeline: NativeRenderPipeline,
        started: Instant,
        before: Duration,
    ) -> Result<NativePreviewReport, NativePreviewError> {
        let renderer = self.pipeline.renderer()?;
        let surface = renderer
            .output_surface
            .as_ref()
            .ok_or(MetalError::Layout("RGBA8 surface disappeared"))?;
        if surface.layout.width() != dispatch.width || surface.layout.height() != dispatch.height {
            return Err(MetalError::Layout("RGBA8 presentation dimensions drifted").into());
        }
        let outcome = self.presenter.present_rgba8(
            &surface.buffer,
            dispatch.width,
            dispatch.height,
            surface.layout.stride(0),
        )?;
        let upload_bytes = dispatch
            .upload_bytes
            .checked_add(std::mem::size_of::<[u32; 3]>())
            .ok_or(MetalError::SizeOverflow("native presentation upload count"))?;
        let render_pipeline = match pipeline {
            NativeRenderPipeline::TwoD => &renderer.raster,
            NativeRenderPipeline::ThreeD => &renderer.three_d,
        };
        let mut metal = renderer.report(
            render_pipeline,
            dispatch.threads_per_threadgroup,
            upload_bytes,
            0,
            dispatch.raw_surface_reused,
            dispatch.output_surface_reused,
            before + started.elapsed(),
            PixelFormat::Rgba8,
            None,
            None,
        );
        metal.prepare = dispatch.prepare;
        metal.device_seconds = dispatch.device_seconds;
        Ok(NativePreviewReport {
            metal,
            presentation: self.presenter.pipeline_info(),
            outcome,
        })
    }
}

struct SurfaceSlot {
    bytes: usize,
    buffer: SharedBuffer,
}

struct OutputSurfaceSlot {
    layout: FrameLayout,
    buffer: SharedBuffer,
}

/// Return whether the existing lifetime-held surface was reused.
fn ensure_surface(
    gateway: Gateway,
    slot: &mut Option<SurfaceSlot>,
    bytes: usize,
) -> Result<bool, MetalError> {
    if slot.as_ref().is_some_and(|surface| surface.bytes == bytes) {
        return Ok(true);
    }
    let buffer = gateway.buffer_zeroed(bytes)?;
    *slot = Some(SurfaceSlot { bytes, buffer });
    Ok(false)
}

/// Return whether the exact negotiated layout's lifetime-held surface was
/// reused. Byte length alone is insufficient: equal-size layouts can put
/// padding at different offsets, and transfer kernels intentionally leave
/// padding untouched.
fn ensure_output_surface(
    gateway: Gateway,
    slot: &mut Option<OutputSurfaceSlot>,
    layout: &FrameLayout,
) -> Result<bool, MetalError> {
    if slot
        .as_ref()
        .is_some_and(|surface| surface.layout == *layout)
    {
        return Ok(true);
    }
    let buffer = gateway.buffer_zeroed(layout.total_bytes())?;
    *slot = Some(OutputSurfaceSlot {
        layout: layout.clone(),
        buffer,
    });
    Ok(false)
}

fn validate_yuv_output(
    layout: &FrameLayout,
    config: FrameConfig,
    expected_format: PixelFormat,
    range: ColorRange,
) -> Result<(), MetalError> {
    if expected_format == PixelFormat::P010 && range != ColorRange::Limited {
        return Err(FrameError::UnsupportedConversion("P010 output is limited-range only").into());
    }
    let expected = match expected_format {
        PixelFormat::Nv12 => "Nv12 destination",
        PixelFormat::P010 => "P010 destination",
        _ => return Err(MetalError::Layout("non-YUV output format selected")),
    };
    if layout.format() != expected_format {
        return Err(FrameError::FormatMismatch {
            expected,
            got: layout.format(),
        }
        .into());
    }
    if layout.width() != config.viewport.width || layout.height() != config.viewport.height {
        return Err(FrameError::DimensionMismatch.into());
    }
    Ok(())
}

fn build_transfer_table() -> (Vec<u32>, Digest) {
    let tables = fmn_frame::transfer::tables();
    let mut bytes = Vec::with_capacity(TRANSFER_TABLE_ENTRIES * 2);
    for bits in 0..=u16::MAX {
        bytes.push(tables.srgb8_from_f16(bits));
    }
    for bits in 0..=u16::MAX {
        bytes.push(tables.linear8_from_f16(bits));
    }
    let digest = sha256(&bytes);
    let (chunks, remainder) = bytes.as_chunks::<4>();
    debug_assert!(remainder.is_empty());
    let words = chunks
        .iter()
        .map(|chunk| u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect::<Vec<_>>();
    debug_assert_eq!(words.len(), TRANSFER_TABLE_WORDS);
    (words, digest)
}

fn checked_u32(value: usize, name: &'static str) -> Result<u32, MetalError> {
    u32::try_from(value).map_err(|_| MetalError::SizeOverflow(name))
}

const fn color_range_code(range: ColorRange) -> u32 {
    match range {
        ColorRange::Limited => 0,
        ColorRange::Full => 1,
    }
}

const fn chroma_siting_code(siting: ChromaSiting) -> u32 {
    match siting {
        ChromaSiting::Left => 0,
        ChromaSiting::Center => 1,
    }
}

fn validate_threadgroup(
    pipeline: &Pipeline,
    kernel: &'static str,
    x: usize,
    y: usize,
) -> Result<(), MetalError> {
    let requested = x
        .checked_mul(y)
        .ok_or(MetalError::SizeOverflow("threadgroup size"))?;
    let maximum = pipeline.max_threads_per_threadgroup();
    if requested > maximum {
        return Err(MetalError::ThreadgroupTooLarge {
            kernel,
            requested,
            maximum,
        });
    }
    Ok(())
}

fn verify_status(
    status: &SharedBuffer,
    groups: usize,
    kernel: &'static str,
) -> Result<(), MetalError> {
    let mut words = vec![0u32; groups];
    status.read_u32(&mut words)?;
    let completed = words
        .iter()
        .filter(|&&word| word == STATUS_COMPLETE)
        .count();
    if completed != groups {
        return Err(MetalError::IncompleteDispatch {
            kernel,
            completed,
            expected: groups,
        });
    }
    Ok(())
}

fn render_cpu_rgba8(
    plan: &RenderPlan,
    mono: &MonoTable,
    binning: &Binning,
    config: FrameConfig,
    threads: usize,
) -> Result<FrameBuffer, MetalError> {
    let job = FrameJob::with_identity(plan, mono, binning, config, EngineIdentity::fast())?;
    let raw = job.render(threads)?;
    let layout = FrameLayout::tight(
        PixelFormat::Rgba8,
        config.viewport.width,
        config.viewport.height,
    )?;
    let mut output = FrameBuffer::new(layout);
    fmn_frame::convert::rgba16f_to_rgba8(&raw, &mut output)?;
    Ok(output)
}

fn render_cpu_three_d_rgba8(
    job: &ThreeDJob<'_>,
    threads: usize,
) -> Result<FrameBuffer, MetalError> {
    let raw = job.render(threads)?;
    let layout = FrameLayout::tight(
        PixelFormat::Rgba8,
        raw.layout().width(),
        raw.layout().height(),
    )?;
    let mut output = FrameBuffer::new(layout);
    fmn_frame::convert::rgba16f_to_rgba8(&raw, &mut output)?;
    Ok(output)
}

#[derive(Debug)]
struct FlatFrame {
    params_u32: Vec<u32>,
    params_f32: Vec<f32>,
    segments: Vec<f32>,
    pieces: Vec<f32>,
    joins: Vec<f32>,
    stations: Vec<f32>,
    draw_u32: Vec<u32>,
    draw_f32: Vec<f32>,
    styles: Vec<f32>,
    tile_offsets: Vec<u32>,
    tile_draws: Vec<u32>,
    tile_flags: Vec<u32>,
}

impl FlatFrame {
    fn derive(job: &FrameJob<'_>) -> Result<Self, MetalError> {
        let config = job.frame_config();
        let binning = job.frame_binning();
        let tile = binning.tiling().fine_tile.max(1);
        let cols = config.viewport.width.div_ceil(tile);
        let rows = config.viewport.height.div_ceil(tile);
        if binning.tile_count()
            != (cols as usize)
                .checked_mul(rows as usize)
                .ok_or(MetalError::SizeOverflow("tile count"))?
        {
            return Err(MetalError::Layout("binning grid does not match the frame"));
        }
        if binning.offsets().len() != binning.tile_count() + 1
            || binning.draws().len() != binning.flags().len()
        {
            return Err(MetalError::Layout("CSR arrays are not parallel"));
        }

        let samples = match config.aa {
            AaPolicy::Adaptive => 1,
            AaPolicy::Ssaa2x => 2,
            AaPolicy::Ssaa4x => 4,
        };
        let mut flat = Self {
            params_u32: vec![
                config.viewport.width,
                config.viewport.height,
                tile,
                cols,
                samples,
                u32::try_from(job.prepared_draws().len())
                    .map_err(|_| MetalError::SizeOverflow("draw count"))?,
            ],
            params_f32: vec![
                config.background.r as f32,
                config.background.g as f32,
                config.background.b as f32,
                config.background.a as f32,
            ],
            segments: Vec::new(),
            pieces: Vec::new(),
            joins: Vec::new(),
            stations: Vec::new(),
            draw_u32: Vec::with_capacity(job.prepared_draws().len() * DRAW_U32_STRIDE),
            draw_f32: Vec::with_capacity(job.prepared_draws().len() * DRAW_F32_STRIDE),
            styles: Vec::with_capacity(job.prepared_draws().len() * STYLE_STRIDE),
            tile_offsets: binning.offsets().to_vec(),
            tile_draws: binning.draws().to_vec(),
            tile_flags: binning.flags().to_vec(),
        };

        for draw in job.prepared_draws() {
            match draw {
                Some(draw) => flat.push_draw(job, draw)?,
                None => flat.push_empty_draw(),
            }
        }
        flat.validate()?;
        Ok(flat)
    }

    fn push_draw(&mut self, job: &FrameJob<'_>, draw: &Draw) -> Result<(), MetalError> {
        if draw.style.fill_profile.is_some() {
            return Err(MetalError::UnsupportedFillProfile);
        }
        if draw.style.stroke_profile.is_some() {
            return Err(MetalError::UnsupportedStrokeProfile);
        }
        let config = job.frame_config();
        let first_segment = scalar_row(&self.segments, SEGMENT_STRIDE, "segment index")?;
        for segment in job.segments_of(draw) {
            push_segment(
                &mut self.segments,
                segment,
                config,
                draw.translate,
                draw.straight_segments,
            );
        }
        let segment_count = scalar_row(&self.segments, SEGMENT_STRIDE, "segment count")?
            .checked_sub(first_segment)
            .ok_or(MetalError::Layout("segment range reversed"))?;

        let first_piece = scalar_row(&self.pieces, PIECE_STRIDE, "piece index")?;
        for piece in job.pieces_of(draw) {
            self.pieces.extend_from_slice(&[
                (piece.p0[0] + draw.translate[0]) as f32,
                (piece.p0[1] + draw.translate[1]) as f32,
                (piece.p1[0] + draw.translate[0]) as f32,
                (piece.p1[1] + draw.translate[1]) as f32,
                (piece.p2[0] + draw.translate[0]) as f32,
                (piece.p2[1] + draw.translate[1]) as f32,
            ]);
        }
        let piece_count = scalar_row(&self.pieces, PIECE_STRIDE, "piece count")?
            .checked_sub(first_piece)
            .ok_or(MetalError::Layout("piece range reversed"))?;

        let first_join = scalar_row(&self.joins, JOIN_STRIDE, "join index")?;
        for join in job.joins_of(draw) {
            self.joins.extend_from_slice(&[
                join.anchor[0] as f32,
                join.anchor[1] as f32,
                join.t_in[0] as f32,
                join.t_in[1] as f32,
                join.t_out[0] as f32,
                join.t_out[1] as f32,
                join.half_width as f32,
                join.bisector[0] as f32,
                join.bisector[1] as f32,
                join.n_in[0] as f32,
                join.n_in[1] as f32,
                join.n_out[0] as f32,
                join.n_out[1] as f32,
            ]);
        }
        let join_count = scalar_row(&self.joins, JOIN_STRIDE, "join count")?
            .checked_sub(first_join)
            .ok_or(MetalError::Layout("join range reversed"))?;

        let first_station = scalar_row(&self.stations, STATION_STRIDE, "station index")?;
        let mut multi_contour_gradient = false;
        if let Some(field) = job.field_of(draw) {
            let (points, params, next, edge_params) = field.stations();
            if points.len() != params.len() {
                return Err(MetalError::Layout("gradient stations are not parallel"));
            }
            multi_contour_gradient = field.has_explicit_contours();
            if multi_contour_gradient
                && (points.len() != next.len() || points.len() != edge_params.len())
            {
                return Err(MetalError::Layout(
                    "gradient contour edges are not parallel",
                ));
            }
            for (offset, (point, &param)) in points.iter().zip(params).enumerate() {
                let local_next = if multi_contour_gradient {
                    next[offset]
                } else if offset + 1 < points.len() {
                    offset + 1
                } else {
                    0
                };
                if local_next >= points.len() {
                    return Err(MetalError::Layout("gradient contour edge escapes draw"));
                }
                let local_next = u32::try_from(local_next)
                    .map_err(|_| MetalError::SizeOverflow("gradient next station"))?;
                let global_next = first_station
                    .checked_add(local_next)
                    .ok_or(MetalError::SizeOverflow("gradient next station"))?;
                let edge_param = if multi_contour_gradient {
                    edge_params[offset]
                } else if offset + 1 < params.len() {
                    params[offset + 1]
                } else {
                    1.0
                };
                self.stations.extend_from_slice(&[
                    (point[0] + draw.translate[0]) as f32,
                    (point[1] + draw.translate[1]) as f32,
                    param as f32,
                    f32::from_bits(global_next),
                    edge_param as f32,
                ]);
            }
        }
        let station_count = scalar_row(&self.stations, STATION_STRIDE, "station count")?
            .checked_sub(first_station)
            .ok_or(MetalError::Layout("station range reversed"))?;

        let mut flags = 0;
        if draw.draws_fill {
            flags |= DRAW_FILL;
        }
        if draw.draws_stroke {
            flags |= DRAW_STROKE;
        }
        if draw.style.stroke_behind {
            flags |= STROKE_BEHIND;
        }
        if draw.flat_fill.is_some() {
            flags |= FLAT_FILL;
        }
        if multi_contour_gradient {
            flags |= MULTI_CONTOUR_GRADIENT;
        }
        let joint = match draw.style.joint_type {
            JointType::Auto | JointType::NoJoint => 0,
            JointType::Bevel => 1,
            JointType::Miter => 2,
        };
        self.draw_u32.extend_from_slice(&[
            first_segment,
            segment_count,
            first_piece,
            piece_count,
            first_join,
            join_count,
            first_station,
            station_count,
            flags,
            joint,
        ]);
        let stroke_slab = draw.stroke.map_or([0.0; 4], |stroke| stroke.slab);
        self.draw_f32.extend(
            draw.fill_slab
                .into_iter()
                .chain(stroke_slab)
                .map(|value| value as f32),
        );
        self.styles.extend_from_slice(&[
            draw.style.fill_rgba[0],
            draw.style.fill_rgba[1],
            draw.style.fill_rgba[2],
            draw.style.fill_rgba[3],
            draw.style.fill_rgba_end[0],
            draw.style.fill_rgba_end[1],
            draw.style.fill_rgba_end[2],
            draw.style.fill_rgba_end[3],
            draw.style.stroke_rgba[0],
            draw.style.stroke_rgba[1],
            draw.style.stroke_rgba[2],
            draw.style.stroke_rgba[3],
            draw.style.stroke_rgba_end[0],
            draw.style.stroke_rgba_end[1],
            draw.style.stroke_rgba_end[2],
            draw.style.stroke_rgba_end[3],
            crate::stroke::width_px(draw.style.stroke_width, config.map) as f32,
            crate::stroke::width_px(draw.style.stroke_width_end, config.map) as f32,
            crate::fill::border_width_px(draw.style.fill_border_width, config.map) as f32,
            draw.style.anti_alias_width,
        ]);
        Ok(())
    }

    fn push_empty_draw(&mut self) {
        self.draw_u32
            .extend(std::iter::repeat_n(0, DRAW_U32_STRIDE));
        self.draw_f32
            .extend(std::iter::repeat_n(0.0, DRAW_F32_STRIDE));
        self.styles.extend(std::iter::repeat_n(0.0, STYLE_STRIDE));
    }

    fn validate(&self) -> Result<(), MetalError> {
        for (slice, stride, name) in [
            (self.segments.as_slice(), SEGMENT_STRIDE, "segments"),
            (self.pieces.as_slice(), PIECE_STRIDE, "pieces"),
            (self.joins.as_slice(), JOIN_STRIDE, "joins"),
            (self.stations.as_slice(), STATION_STRIDE, "stations"),
            (self.draw_f32.as_slice(), DRAW_F32_STRIDE, "draw_f32"),
            (self.styles.as_slice(), STYLE_STRIDE, "styles"),
        ] {
            if !slice.len().is_multiple_of(stride) {
                return Err(MetalError::Layout(name));
            }
        }
        if !self.draw_u32.len().is_multiple_of(DRAW_U32_STRIDE) {
            return Err(MetalError::Layout("draw_u32"));
        }
        let draws = self.draw_u32.len() / DRAW_U32_STRIDE;
        if self.draw_f32.len() / DRAW_F32_STRIDE != draws
            || self.styles.len() / STYLE_STRIDE != draws
            || self.params_u32.get(5).copied() != u32::try_from(draws).ok()
        {
            return Err(MetalError::Layout("draw tables are not parallel"));
        }
        Ok(())
    }

    fn tile(&self) -> usize {
        self.params_u32[2] as usize
    }

    fn cols(&self) -> usize {
        self.params_u32[3] as usize
    }

    fn rows(&self) -> usize {
        (self.params_u32[1] as usize).div_ceil(self.tile())
    }

    fn upload_bytes(&self) -> Result<usize, MetalError> {
        let scalars = [
            self.params_u32.len(),
            self.params_f32.len(),
            self.segments.len(),
            self.pieces.len(),
            self.joins.len(),
            self.stations.len(),
            self.draw_u32.len(),
            self.draw_f32.len(),
            self.styles.len(),
            self.tile_offsets.len(),
            self.tile_draws.len(),
            self.tile_flags.len(),
        ]
        .into_iter()
        .try_fold(0usize, |sum, len| sum.checked_add(len))
        .ok_or(MetalError::SizeOverflow("frame upload scalar count"))?;
        checked_bytes(scalars, 4, "frame upload bytes")
    }
}

#[derive(Debug)]
struct FlatThreeDFrame<'a> {
    params_u32: Vec<u32>,
    params_f32: Vec<f32>,
    triangles: Vec<f32>,
    /// Each triangle's slab of `draw_f32`, the one the kernel shades it
    /// with: its draw's, or, in a dot cloud's draw, its dot's.
    triangle_slabs: Vec<u32>,
    /// One row a draw: its first triangle, its triangle count, its shader,
    /// whether it depth-tests, and its texture row. A dot cloud is one draw
    /// of every dot's triangles, in order.
    draw_u32: Vec<u32>,
    /// The shading slabs, `THREE_D_DRAW_F32_STRIDE` scalars each, in draw
    /// order: one a draw, and one a dot of a cloud's draw, the slab of the
    /// dot's true dot. So a frame of true dots has one a draw, and a cloud's
    /// frame has the slabs of its true dots' frame.
    draw_f32: Vec<f32>,
    tile_offsets: Vec<u32>,
    tile_draws: Vec<u32>,
    /// CSR over `tile_draws`: command `c`'s triangles are
    /// `tile_triangles[command_triangles[c]..command_triangles[c + 1]]`.
    command_triangles: Vec<u32>,
    tile_triangles: Vec<u32>,
    /// One row per textured draw: the light texture's first texel, width and
    /// height; the dark texture's (first texel `THREE_D_NO_TEXTURE` when
    /// none); the wrap codes (`u | v << 4`); and whether zero alpha discards.
    texture_u32: Vec<u32>,
    /// Every texture the frame samples, once each, in the order the rows
    /// first name them. Their premultiplied linear texels follow one another
    /// in the texel buffer ([`FlatThreeDFrame::texels`]), which a renderer
    /// keeps for the next frame that samples the same textures.
    textures: Vec<&'a Texture>,
    /// The texels of `textures`.
    texel_count: usize,
    /// The job's bloom, run on the raw surface after the raster.
    bloom: Option<Bloom>,
    /// The host threads the frame's preparation and checks may use (the
    /// job's [`ThreeDJob::preparation_threads`]). The tables do not depend on
    /// it.
    threads: usize,
}

/// The kernel's code for a wrap mode.
const fn three_d_wrap_code(wrap: TextureWrap) -> u32 {
    match wrap {
        TextureWrap::Repeat => 0,
        TextureWrap::ClampToEdge => 1,
        TextureWrap::MirroredRepeat => 2,
    }
}

/// Which of a draw's triangles a tile command lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriangleBins {
    /// Only the triangles whose f32 pixel bounds meet the tile.
    PerTile,
    /// Every triangle of the draw, in every tile the draw is binned to (the
    /// kernel's behaviour before per-tile lists; kept as the test reference).
    #[cfg_attr(not(test), allow(dead_code))]
    Whole,
}

impl<'a> FlatThreeDFrame<'a> {
    #[cfg(test)]
    fn derive(job: &ThreeDJob<'a>) -> Result<Self, MetalError> {
        Self::derive_with(job, TriangleBins::PerTile)
    }

    #[cfg(test)]
    fn derive_with(job: &ThreeDJob<'a>, bins: TriangleBins) -> Result<Self, MetalError> {
        Self::derive_on(job, bins, job.preparation_threads())
    }

    /// The frame on up to `threads` host threads, its rows freshly allocated.
    #[cfg(test)]
    fn derive_on(
        job: &ThreeDJob<'a>,
        bins: TriangleBins,
        threads: usize,
    ) -> Result<Self, MetalError> {
        Self::derive_over(job, bins, threads, Vec::new())
    }

    /// The frame on the job's threads with per-tile bins, as the renderer
    /// draws it ([`FlatThreeDFrame::derive_over`]), its triangle rows
    /// written over `spare`, the rows of an earlier frame (FL-034).
    fn derive_reusing(job: &ThreeDJob<'a>, spare: Vec<f32>) -> Result<Self, MetalError> {
        Self::derive_over(job, TriangleBins::PerTile, job.preparation_threads(), spare)
    }

    /// The frame on up to `threads` host threads, its triangle rows written
    /// over `spare`: the same tables, and the same error, on any number of
    /// threads and over any spare. Every row is written before it is read,
    /// so a spare with room for the frame's rows is written over, only rows
    /// past its own zeroed first (FL-034). A spare without room, or with
    /// room for more than twice the frame's rows, is let go, so a frame
    /// never holds a spare beside its rows and a smaller frame does not keep
    /// a larger one's memory.
    fn derive_over(
        job: &ThreeDJob<'a>,
        bins: TriangleBins,
        threads: usize,
        spare: Vec<f32>,
    ) -> Result<Self, MetalError> {
        let camera = job.camera();
        let width = camera.pixel_width();
        let height = camera.pixel_height();
        let tile = job.tiling().fine_tile.max(1);
        let cols = width.div_ceil(tile);
        let sample_grid = job.sample_grid();
        if !matches!(sample_grid, 1 | 2 | 4) {
            return Err(MetalError::Layout("unsupported 3D sample grid"));
        }
        let threads = crate::effective_threads(threads).max(1);
        // The frame's triangle rows are reserved once, at their exact count,
        // instead of growing a triangle at a time (a frame of 50,000 dots
        // holds about 22 MB of them). The rows are unchanged.
        let job_triangles = job
            .prepared_draws()
            .iter()
            .map(|draw| match &draw.primitive {
                CompiledPrimitive::Triangles { triangles, .. } => triangles.len(),
                CompiledPrimitive::Vector(_) | CompiledPrimitive::DotCloud { .. } => 0,
            })
            .try_fold(0_usize, usize::checked_add)
            .ok_or(MetalError::SizeOverflow("3D triangles"))?;
        // A cloud's dots are compiled here, each into the slab and rows of
        // its true dot (DotCloudDraw), and the cloud is one draw of them: at
        // every pixel the kernel meets the true dots' frame's triangles, in
        // its order, each shaded with its true dot's slab.
        let mut clouds = compile_three_d_clouds(job, job_triangles, threads)?;
        let cloud_rows = |runs: &[CloudRun]| runs.iter().map(|run| run.rows.len()).sum::<usize>();
        let cloud_dots = |runs: &[CloudRun]| runs.iter().map(|run| run.counts.len()).sum::<usize>();
        // Each run's dots' bounds, kept past the runs for the tile lists.
        let dot_bounds = clouds
            .iter_mut()
            .map(|runs| {
                runs.iter_mut()
                    .map(|run| std::mem::take(&mut run.bounds))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let draws = job.prepared_draws().len();
        let slabs = job
            .prepared_draws()
            .iter()
            .map(|draw| match &draw.primitive {
                CompiledPrimitive::DotCloud { cloud } => {
                    clouds.get(*cloud).map(|runs| cloud_dots(runs))
                }
                CompiledPrimitive::Triangles { .. } | CompiledPrimitive::Vector(_) => Some(1),
            })
            .try_fold(0_usize, |sum, slabs| sum.checked_add(slabs?))
            .ok_or(MetalError::SizeOverflow("3D slab count"))?;
        let draw_count =
            u32::try_from(draws).map_err(|_| MetalError::SizeOverflow("3D draw count"))?;
        let background = camera.background();
        let mut flat = Self {
            params_u32: vec![width, height, tile, cols, sample_grid, draw_count],
            params_f32: vec![
                background.r as f32,
                background.g as f32,
                background.b as f32,
                background.a as f32,
            ],
            triangles: spare,
            triangle_slabs: Vec::new(),
            draw_u32: Vec::with_capacity(draws * THREE_D_DRAW_U32_STRIDE),
            draw_f32: Vec::with_capacity(slabs * THREE_D_DRAW_F32_STRIDE),
            tile_offsets: Vec::new(),
            tile_draws: Vec::new(),
            command_triangles: Vec::new(),
            tile_triangles: Vec::new(),
            texture_u32: Vec::new(),
            textures: Vec::new(),
            texel_count: 0,
            bloom: job.bloom().cloned(),
            threads,
        };
        let mut draw_bounds = Vec::with_capacity(draws);
        // Whether every draw scalar and row the frame writes is finite,
        // checked as they are written (see `validate_with`).
        let mut finite = true;
        let mut uploaded = std::collections::HashMap::new();
        let triangle_scalars = clouds
            .iter()
            .map(|runs| cloud_rows(runs))
            .try_fold(job_triangles, usize::checked_add)
            .and_then(|triangles| triangles.checked_mul(THREE_D_TRIANGLE_STRIDE))
            .ok_or(MetalError::SizeOverflow("3D triangles"))?;
        // A spare too small is let go before the rows are reserved, rather
        // than grown: growing would copy its stale rows and hold both.
        let capacity = flat.triangles.capacity();
        if capacity < triangle_scalars || capacity / 2 > triangle_scalars {
            flat.triangles = Vec::new();
        }
        flat.triangles.truncate(triangle_scalars);
        flat.triangles
            .try_reserve_exact(triangle_scalars - flat.triangles.len())
            .map_err(|_| MetalError::SizeOverflow("3D triangles"))?;
        flat.triangle_slabs
            .try_reserve_exact(triangle_scalars / THREE_D_TRIANGLE_STRIDE)
            .map_err(|_| MetalError::SizeOverflow("3D triangles"))?;
        // Each cloud run's first slab and its dots' bounds.
        let mut cloud_slabs = Vec::new();

        // Each draw's triangles and the row of the first, in draw order; the
        // rows are written once every draw's row is in place.
        let mut pieces = Vec::with_capacity(job.prepared_draws().len());
        let mut next_triangle = 0_usize;
        for (draw_index, draw) in job.prepared_draws().iter().enumerate() {
            if let CompiledPrimitive::DotCloud { cloud } = draw.primitive {
                let (Some(runs), Some(bounds)) = (clouds.get(cloud), dot_bounds.get(cloud)) else {
                    return Err(MetalError::Layout("3D dot cloud missing"));
                };
                let first_triangle = u32::try_from(next_triangle)
                    .map_err(|_| MetalError::SizeOverflow("3D triangle index"))?;
                // The draw's bounds are its dots' union: its tiles are every
                // tile one of its true dots' draws is binned to, and more.
                let mut cloud_bounds = None;
                for (run, run_bounds) in runs.iter().zip(bounds) {
                    finite &= !run.non_finite;
                    pieces.push(TrianglePiece {
                        first: next_triangle,
                        rows: PieceRows::Kernel(&run.rows),
                    });
                    cloud_slabs.push((flat.slab_count(), run_bounds.as_slice()));
                    for ((slab, &count), &dot) in run.slabs.iter().zip(&run.counts).zip(run_bounds)
                    {
                        let slab_index = u32::try_from(flat.slab_count())
                            .map_err(|_| MetalError::SizeOverflow("3D slab index"))?;
                        flat.draw_f32.extend_from_slice(slab);
                        flat.triangle_slabs
                            .extend(std::iter::repeat_n(slab_index, count as usize));
                        next_triangle += count as usize;
                        cloud_bounds = union_three_d_bounds(cloud_bounds, dot);
                    }
                }
                let triangle_count = u32::try_from(next_triangle)
                    .map_err(|_| MetalError::SizeOverflow("3D triangle count"))?
                    - first_triangle;
                flat.draw_u32.extend_from_slice(&[
                    first_triangle,
                    triangle_count,
                    THREE_D_SHADER_DOT,
                    u32::from(draw.depth_test),
                    THREE_D_NO_TEXTURE,
                ]);
                draw_bounds.push(cloud_bounds);
                continue;
            }
            let CompiledPrimitive::Triangles { triangles, shader } = &draw.primitive else {
                return Err(MetalError::UnsupportedThreeDPrimitive {
                    draw: draw_index,
                    primitive: "retained-vector",
                });
            };
            let (shader_code, texture_row) = match *shader {
                Shader::Gouraud => (THREE_D_SHADER_GOURAUD, THREE_D_NO_TEXTURE),
                Shader::Dot { .. } => (THREE_D_SHADER_DOT, THREE_D_NO_TEXTURE),
                Shader::Texture { material, .. } => (
                    THREE_D_SHADER_TEXTURE,
                    flat.push_texture_row(material, &mut uploaded)?,
                ),
            };

            let first_triangle = u32::try_from(next_triangle)
                .map_err(|_| MetalError::SizeOverflow("3D triangle index"))?;
            pieces.push(TrianglePiece {
                first: next_triangle,
                rows: PieceRows::Raster(triangles),
            });
            // No overflow: the sum of every draw's triangles was checked above.
            next_triangle += triangles.len();
            let triangle_count = u32::try_from(next_triangle)
                .map_err(|_| MetalError::SizeOverflow("3D triangle count"))?
                .checked_sub(first_triangle)
                .ok_or(MetalError::Layout("3D triangle range reversed"))?;
            flat.draw_u32.extend_from_slice(&[
                first_triangle,
                triangle_count,
                shader_code,
                u32::from(draw.depth_test),
                texture_row,
            ]);
            let slab_index = u32::try_from(flat.slab_count())
                .map_err(|_| MetalError::SizeOverflow("3D slab index"))?;
            let slab = three_d_shader_slab(*shader);
            finite &= scalars_finite(&slab);
            flat.draw_f32.extend_from_slice(&slab);
            flat.triangle_slabs
                .extend(std::iter::repeat_n(slab_index, triangle_count as usize));
            draw_bounds.push(draw.bounds);
        }
        // The pieces hold every row once, in order, so the flatten writes
        // every scalar, a spare's included.
        let covered = pieces.iter().try_fold(0_usize, |row, piece| {
            (piece.first == row).then(|| row + piece.rows.len())
        });
        if covered.and_then(|rows| rows.checked_mul(THREE_D_TRIANGLE_STRIDE))
            != Some(triangle_scalars)
        {
            return Err(MetalError::Layout("3D triangle rows not covered once"));
        }
        // Within the reservation: `triangle_scalars` is every draw's rows.
        flat.triangles.resize(triangle_scalars, 0.0);
        finite &= flatten_three_d_triangles(&pieces, &mut flat.triangles, flat.threads);
        // The clouds' runs are in the frame's rows now: free them before the
        // bins and tile lists are made.
        drop(pieces);
        drop(clouds);

        (flat.tile_offsets, flat.tile_draws) =
            stable_three_d_bins(&draw_bounds, width, height, tile, flat.threads)?;
        // A true dot's draw listed its triangles only in the tiles it was
        // binned to; in its cloud's draw, its triangles keep to those tiles
        // (`DotTiles`). The bins refused any dot's bounds that are not
        // finite, through its cloud's.
        let within = (!cloud_slabs.is_empty()).then_some(DotTiles {
            triangle_slabs: &flat.triangle_slabs,
            runs: &cloud_slabs,
        });
        (flat.command_triangles, flat.tile_triangles) = three_d_tile_triangles_within(
            &flat.triangles,
            &flat.draw_u32,
            &flat.tile_offsets,
            &flat.tile_draws,
            [width, height, tile],
            bins,
            flat.threads,
            within,
        )?;
        drop(cloud_slabs);
        drop(dot_bounds);
        flat.validate_with(Some(finite))?;
        Ok(flat)
    }

    /// The shading slabs written so far.
    fn slab_count(&self) -> usize {
        self.draw_f32.len() / THREE_D_DRAW_F32_STRIDE
    }

    /// A textured draw's row, uploading each of its textures the first time
    /// the frame meets it.
    fn push_texture_row(
        &mut self,
        material: TextureMaterial<'a>,
        uploaded: &mut std::collections::HashMap<*const Texture, [u32; 3]>,
    ) -> Result<u32, MetalError> {
        let light = self.upload_texture(material.light, uploaded)?;
        let dark = match material.dark {
            Some(dark) => self.upload_texture(dark, uploaded)?,
            None => [THREE_D_NO_TEXTURE, 0, 0],
        };
        let row = u32::try_from(self.texture_u32.len() / THREE_D_TEXTURE_U32_STRIDE)
            .map_err(|_| MetalError::SizeOverflow("3D texture row"))?;
        self.texture_u32.extend_from_slice(&[
            light[0],
            light[1],
            light[2],
            dark[0],
            dark[1],
            dark[2],
            three_d_wrap_code(material.sampler.wrap_u)
                | (three_d_wrap_code(material.sampler.wrap_v) << 4),
            u32::from(material.discard_transparent),
        ]);
        Ok(row)
    }

    /// The first texel, width and height of `texture` in the frame's texels.
    fn upload_texture(
        &mut self,
        texture: &'a Texture,
        uploaded: &mut std::collections::HashMap<*const Texture, [u32; 3]>,
    ) -> Result<[u32; 3], MetalError> {
        let key: *const Texture = texture;
        if let Some(&placed) = uploaded.get(&key) {
            return Ok(placed);
        }
        let first = u32::try_from(self.texel_count)
            .map_err(|_| MetalError::SizeOverflow("3D texel index"))?;
        self.texel_count = self
            .texel_count
            .checked_add(texture.premultiplied_texels().len())
            .ok_or(MetalError::SizeOverflow("3D texels"))?;
        self.textures.push(texture);
        let placed = [first, texture.width(), texture.height()];
        uploaded.insert(key, placed);
        Ok(placed)
    }

    /// Every texture's premultiplied linear texels, one after another in the
    /// order the rows place them, four scalars a texel: what the kernel
    /// samples.
    fn texels(&self) -> Result<Vec<f32>, MetalError> {
        let scalars = self
            .texel_count
            .checked_mul(4)
            .ok_or(MetalError::SizeOverflow("3D texels"))?;
        let mut texels = Vec::new();
        texels
            .try_reserve_exact(scalars)
            .map_err(|_| MetalError::SizeOverflow("3D texels"))?;
        for texture in &self.textures {
            for texel in texture.premultiplied_texels() {
                texels.extend_from_slice(texel);
            }
        }
        if texels.iter().any(|value| !value.is_finite()) {
            return Err(MetalError::Layout(
                "3D f32 packet contains a non-finite value",
            ));
        }
        Ok(texels)
    }

    /// What the frame's texels are: each texture's digest (its content
    /// address, or its build's identity) and size, in order. Frames with
    /// equal keys sample equal texels.
    fn texel_key(&self) -> Vec<(Digest, u32, u32)> {
        self.textures
            .iter()
            .map(|texture| (texture.digest(), texture.width(), texture.height()))
            .collect()
    }

    /// [`Self::validate_with`], checking every draw scalar and row here.
    #[cfg(test)]
    fn validate(&self) -> Result<(), MetalError> {
        self.validate_with(None)
    }

    /// Refuse a frame the kernel cannot draw as it is. `written_finite` is
    /// whether every draw scalar and triangle row is finite, when whoever
    /// wrote them checked them as it did (the derive); `None` checks them
    /// here. Either way the refusal is the same, in the same order.
    fn validate_with(&self, written_finite: Option<bool>) -> Result<(), MetalError> {
        if self.params_u32.len() != 6 || self.params_f32.len() != 4 {
            return Err(MetalError::Layout("3D frame parameters"));
        }
        if !self.triangles.len().is_multiple_of(THREE_D_TRIANGLE_STRIDE)
            || !self.draw_u32.len().is_multiple_of(THREE_D_DRAW_U32_STRIDE)
            || !self.draw_f32.len().is_multiple_of(THREE_D_DRAW_F32_STRIDE)
        {
            return Err(MetalError::Layout("3D scalar-table stride"));
        }
        if self.params_f32.iter().any(|value| !value.is_finite())
            || !written_finite.unwrap_or_else(|| {
                all_finite_on(&self.draw_f32, self.threads)
                    && all_finite_on(&self.triangles, self.threads)
            })
        {
            return Err(MetalError::Layout(
                "3D f32 packet contains a non-finite value",
            ));
        }
        self.validate_textures()?;
        let draws = self.draw_u32.len() / THREE_D_DRAW_U32_STRIDE;
        if self.params_u32.get(5).copied() != u32::try_from(draws).ok() {
            return Err(MetalError::Layout("3D draw tables are not parallel"));
        }
        // Every triangle names a slab the kernel can read.
        let slabs = self.slab_count();
        if self.triangle_slabs.len() != self.triangles.len() / THREE_D_TRIANGLE_STRIDE
            || self
                .triangle_slabs
                .iter()
                .any(|&slab| slab as usize >= slabs)
        {
            return Err(MetalError::Layout("3D triangle slabs"));
        }
        let tile_count = self
            .cols()
            .checked_mul(self.rows())
            .ok_or(MetalError::SizeOverflow("3D tile count"))?;
        let tiles_listed = self.tile_offsets.len() == tile_count + 1
            && self.tile_offsets.first().copied() == Some(0)
            && self.tile_offsets.last().copied() == u32::try_from(self.tile_draws.len()).ok()
            && self.tile_offsets.windows(2).all(|pair| pair[0] <= pair[1]);
        let triangles_listed = self.command_triangles.len() == self.tile_draws.len() + 1
            && self.command_triangles.first().copied() == Some(0)
            && self.command_triangles.last().copied()
                == u32::try_from(self.tile_triangles.len()).ok();
        // The commands' checks, in runs on the host workers: every command
        // names a draw; the triangle offsets ascend; every listed triangle is
        // its command's draw's, ascending. A failure is reported in that
        // order whichever run finds it.
        let ranges = self.draw_u32.as_chunks::<THREE_D_DRAW_U32_STRIDE>().0;
        let (tile_draws, offsets, tile_triangles) = (
            &self.tile_draws,
            &self.command_triangles,
            &self.tile_triangles,
        );
        let commands = tile_draws.len();
        let workers = self
            .threads
            .min(commands / COMMANDS_PER_CHECK_WORKER)
            .clamp(1, MAX_HOST_WORKERS);
        let per_worker = commands.div_ceil(workers).max(1);
        let runs = commands.div_ceil(per_worker).max(1);
        let checked = on_host_workers(runs, |run| {
            let run = run * per_worker..commands.min((run + 1) * per_worker);
            if tile_draws[run.clone()]
                .iter()
                .any(|&draw| draw as usize >= draws)
            {
                return CommandCheck::NoDraw;
            }
            if !triangles_listed
                || offsets[run.start..=run.end]
                    .windows(2)
                    .any(|pair| pair[0] > pair[1])
            {
                return CommandCheck::Unordered;
            }
            for command in run {
                let [first, count, ..] = ranges[tile_draws[command] as usize];
                let (lo, hi) = (offsets[command] as usize, offsets[command + 1] as usize);
                // Past the end only when a later run's offsets descend.
                let Some(listed) = tile_triangles.get(lo..hi) else {
                    return CommandCheck::Unordered;
                };
                if listed.windows(2).any(|pair| pair[0] >= pair[1])
                    || listed
                        .iter()
                        .any(|&triangle| triangle < first || triangle - first >= count)
                {
                    return CommandCheck::Outside;
                }
            }
            CommandCheck::Listed
        });
        if !tiles_listed || checked.contains(&CommandCheck::NoDraw) {
            return Err(MetalError::Layout("3D stable tile CSR"));
        }
        if checked.contains(&CommandCheck::Unordered) {
            return Err(MetalError::Layout("3D tile triangle CSR"));
        }
        if checked.contains(&CommandCheck::Outside) {
            return Err(MetalError::Layout("3D tile triangle outside its draw"));
        }
        Ok(())
    }

    /// Every textured draw names a texture row, every other draw none, and
    /// every row's textures lie inside the frame's texels with the kernel's
    /// wrap codes; the texel index of every scalar fits the kernel's `uint`.
    fn validate_textures(&self) -> Result<(), MetalError> {
        if !self
            .texture_u32
            .len()
            .is_multiple_of(THREE_D_TEXTURE_U32_STRIDE)
            || self
                .texel_count
                .checked_mul(4)
                .and_then(|scalars| u32::try_from(scalars).ok())
                .is_none()
        {
            return Err(MetalError::Layout("3D texture tables"));
        }
        let rows = self.texture_u32.len() / THREE_D_TEXTURE_U32_STRIDE;
        for draw in self.draw_u32.as_chunks::<THREE_D_DRAW_U32_STRIDE>().0 {
            let textured = draw[2] == THREE_D_SHADER_TEXTURE;
            let named = draw[4] != THREE_D_NO_TEXTURE;
            if textured != named || (named && draw[4] as usize >= rows) {
                return Err(MetalError::Layout("3D draw texture row"));
            }
        }
        let texel_count = self.texel_count;
        let inside = |first: u32, width: u32, height: u32| {
            width > 0
                && height > 0
                && width <= i32::MAX as u32 / 2
                && height <= i32::MAX as u32 / 2
                && (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|count| count.checked_add(first as usize))
                    .is_some_and(|end| end <= texel_count)
        };
        for row in self.texture_u32.as_chunks::<THREE_D_TEXTURE_U32_STRIDE>().0 {
            let [
                light,
                light_width,
                light_height,
                dark,
                dark_width,
                dark_height,
                wrap,
                discard,
            ] = *row;
            if !inside(light, light_width, light_height)
                || (dark != THREE_D_NO_TEXTURE && !inside(dark, dark_width, dark_height))
                || wrap & 0xf > 2
                || wrap >> 4 > 2
                || discard > 1
            {
                return Err(MetalError::Layout("3D texture row"));
            }
        }
        Ok(())
    }

    fn tile(&self) -> usize {
        self.params_u32[2] as usize
    }

    fn cols(&self) -> usize {
        self.params_u32[3] as usize
    }

    fn rows(&self) -> usize {
        (self.params_u32[1] as usize).div_ceil(self.tile())
    }

    /// The bytes the frame copies to the device: every table (into the
    /// renderer's kept buffers), and the texels unless the renderer kept
    /// them from an earlier frame.
    fn upload_bytes(&self, texels_kept: bool) -> Result<usize, MetalError> {
        let texels = if texels_kept {
            0
        } else {
            self.texel_count
                .checked_mul(4)
                .ok_or(MetalError::SizeOverflow("3D upload scalar count"))?
        };
        let scalars = [
            self.params_u32.len(),
            self.params_f32.len(),
            self.triangles.len(),
            self.draw_u32.len(),
            self.draw_f32.len(),
            self.tile_offsets.len(),
            self.tile_draws.len(),
            self.command_triangles.len(),
            self.tile_triangles.len(),
            self.texture_u32.len(),
            self.triangle_slabs.len(),
            texels,
        ]
        .into_iter()
        .try_fold(0usize, |sum, len| sum.checked_add(len))
        .ok_or(MetalError::SizeOverflow("3D upload scalar count"))?;
        checked_bytes(scalars, 4, "3D upload bytes")
    }
}

/// The last 3D frame's texels on the device, and what they are (FL-033):
/// each texture's content digest and size, in order.
struct ResidentTexels {
    key: Vec<(Digest, u32, u32)>,
    buffer: SharedBuffer,
    bytes: usize,
}

/// The 3D route's tables: parameters (u32 and f32), triangles, draws (u32
/// and f32), tile offsets, tile draws, command triangles, tile triangles,
/// texture rows and triangle slabs.
const THREE_D_TABLES: usize = 11;

/// A frame's table, as the kernel reads it.
#[derive(Clone, Copy)]
enum Table<'t> {
    F32(&'t [f32]),
    U32(&'t [u32]),
}

/// Put `table` on the device in `slot` (FL-033): written over the kept
/// buffer when it fits, else into a new buffer with room for a quarter more
/// scalars (as many as the device allows). The old buffer is dropped before
/// the new one is made, so the renderer never holds two.
fn reside_table(
    gateway: Gateway,
    slot: &mut Option<SharedBuffer>,
    table: Table<'_>,
) -> Result<(), MetalError> {
    let scalars = match table {
        Table::F32(values) => values.len(),
        Table::U32(values) => values.len(),
    };
    let bytes = checked_bytes(scalars, 4, "3D table bytes")?;
    let kept = slot
        .as_ref()
        .is_some_and(|buffer| buffer.len_bytes() >= bytes);
    if !kept {
        *slot = None;
        let room = scalars
            .saturating_add(scalars / 4)
            .min(gateway.max_buffer_length() / 4)
            .max(scalars);
        *slot = Some(gateway.buffer_zeroed(checked_bytes(room, 4, "3D table bytes")?)?);
    }
    let buffer = slot
        .as_mut()
        .ok_or(MetalError::Layout("resident 3D table disappeared"))?;
    match table {
        Table::F32(values) => buffer.write_f32(0, values)?,
        Table::U32(values) => buffer.write_u32(0, values)?,
    }
    Ok(())
}

/// One draw's triangles, and the frame row of the first.
struct TrianglePiece<'r> {
    first: usize,
    rows: PieceRows<'r>,
}

/// A piece's triangles: a draw's raster triangles, or a run of cloud dots'
/// already as their rows ([`CloudRun`]).
#[derive(Clone, Copy)]
enum PieceRows<'r> {
    Raster(&'r [RasterTriangle]),
    Kernel(&'r [[f32; THREE_D_TRIANGLE_STRIDE]]),
}

impl PieceRows<'_> {
    const fn len(self) -> usize {
        match self {
            Self::Raster(triangles) => triangles.len(),
            Self::Kernel(rows) => rows.len(),
        }
    }
}

/// A run of a cloud's dots as the frame holds their true dots (see
/// [`crate::DotCloudDraw`]): for each dot in order, its draw's shader slab, triangle
/// count and bounds; and their triangles' rows, in order.
#[derive(Debug, Default)]
struct CloudRun {
    slabs: Vec<[f32; THREE_D_DRAW_F32_STRIDE]>,
    counts: Vec<u32>,
    bounds: Vec<Option<[f64; 4]>>,
    rows: Vec<[f32; THREE_D_TRIANGLE_STRIDE]>,
    /// Whether a slab or row holds a non-finite scalar, checked as each
    /// dot's are written.
    non_finite: bool,
}

/// A cloud worker compiles at least this many dots; with fewer, the calling
/// thread compiles them all.
const DOTS_PER_CLOUD_WORKER: usize = 2048;

/// Each of the job's clouds as runs of its dots, in order ([`CloudRun`]):
/// every dot compiled as the job would have compiled its true dot, on up to
/// `threads` threads. The runs do not depend on the threads' count: each
/// dot's draw and rows are its own.
///
/// # Errors
/// [`FrameError::TooLarge`] when the rows cannot be allocated, or when they
/// pass the job's limit on raster triangles with the job's own
/// (`job_triangles`), or a run's alone passes one of its preparation limits:
/// limits the job of the clouds' true dots would refuse them under.
fn compile_three_d_clouds(
    job: &ThreeDJob<'_>,
    job_triangles: usize,
    threads: usize,
) -> Result<Vec<Vec<CloudRun>>, MetalError> {
    let too_large = || MetalError::Frame(FrameError::TooLarge);
    let camera = job.camera();
    let limits = job.preparation_limits();
    // Each cloud's runs: its cloud and its first and end dot. A cloud is
    // split as it would be alone, so a run's rows and its own preparation
    // limits are the same however many clouds the job has.
    let mut runs = Vec::new();
    for (index, cloud) in job.clouds().iter().enumerate() {
        let dots = cloud.dots.len();
        let workers = threads
            .min(dots / DOTS_PER_CLOUD_WORKER)
            .clamp(1, MAX_HOST_WORKERS);
        let per_worker = dots.div_ceil(workers).max(1);
        runs.extend(
            (0..dots)
                .step_by(per_worker)
                .map(|first| (index, first, dots.min(first + per_worker))),
        );
    }
    // Every cloud's runs in one phase.
    let compiled = on_host_workers_pulling(runs.len(), threads.min(MAX_HOST_WORKERS), |run| {
        let (index, first, end) = runs[run];
        let cloud = &job.clouds()[index];
        let dots = &cloud.dots[first..end];
        let mut out = CloudRun::default();
        out.slabs.try_reserve_exact(dots.len()).ok()?;
        out.counts.try_reserve_exact(dots.len()).ok()?;
        out.bounds.try_reserve_exact(dots.len()).ok()?;
        // Two triangles a dot unless the clip volume cuts it.
        out.rows.try_reserve(dots.len().checked_mul(2)?).ok()?;
        let mut fits = true;
        crate::three_d::compile_cloud_dots(camera, cloud, dots, limits, |draw, rows| {
            let CompiledPrimitive::Triangles { shader, .. } = &draw.primitive else {
                fits = false;
                return;
            };
            // Past the two rows a dot reserved (a dot the clip volume
            // cuts may make more), the rows grow by a sixteenth rather
            // than double: the run is held until the frame's rows are
            // flattened.
            let grow = rows.len().max(out.rows.len() / 16);
            let room = out.rows.capacity() - out.rows.len() >= rows.len();
            let (Ok(count), Ok(())) = (
                u32::try_from(rows.len()),
                if room {
                    Ok(())
                } else {
                    out.rows.try_reserve_exact(grow)
                },
            ) else {
                fits = false;
                return;
            };
            let slab = three_d_shader_slab(*shader);
            let first = out.rows.len();
            out.rows.extend(rows.iter().map(three_d_triangle_row));
            out.non_finite |=
                !scalars_finite(&slab) || !scalars_finite(out.rows[first..].as_flattened());
            out.slabs.push(slab);
            out.counts.push(count);
            out.bounds.push(draw.bounds);
        })
        .ok()?;
        fits.then_some(out)
    });
    // Each cloud's runs in order, refused as the clouds' compiles one after
    // another would refuse them.
    let mut triangles = job_triangles;
    let mut clouds = Vec::new();
    clouds
        .try_reserve_exact(job.clouds().len())
        .map_err(|_| too_large())?;
    let mut compiled = compiled.into_iter();
    for index in 0..job.clouds().len() {
        let count = runs.iter().filter(|&&(cloud, _, _)| cloud == index).count();
        let mut cloud_runs = Vec::new();
        cloud_runs
            .try_reserve_exact(count)
            .map_err(|_| too_large())?;
        for run in compiled.by_ref().take(count) {
            let run = run.ok_or_else(too_large)?;
            triangles = triangles
                .checked_add(run.rows.len())
                .ok_or_else(too_large)?;
            cloud_runs.push(run);
        }
        if u64::try_from(triangles).map_or(true, |rows| rows > limits.max_raster_triangles) {
            return Err(too_large());
        }
        clouds.push(cloud_runs);
    }
    Ok(clouds)
}

/// A flatten worker takes at least this many triangles; with fewer, the
/// calling thread writes them all.
const TRIANGLES_PER_FLATTEN_WORKER: usize = 4096;

/// The tile lists take a band, and a worker, for at least this many of the
/// frame's triangles; with fewer, the calling thread lists them all.
const TRIANGLES_PER_TILE_WORKER: usize = 4096;

/// A finiteness check worker takes at least this many scalars.
const SCALARS_PER_CHECK_WORKER: usize = 1 << 18;

/// A bins worker takes at least this many draws; with fewer, the calling
/// thread bins them all.
const DRAWS_PER_BIN_WORKER: usize = 4096;

/// The most workers one binning starts: the calling thread then lays out
/// each tile's lists run by run, so more runs cost it more.
const MAX_BIN_WORKERS: usize = 16;

/// A tile-list check worker takes at least this many tile commands.
const COMMANDS_PER_CHECK_WORKER: usize = 8192;

/// What a run of a 3D frame's tile commands is found to be when the frame
/// is checked ([`FlatThreeDFrame::validate`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommandCheck {
    /// Every command's draw and triangle list is in order.
    Listed,
    /// A command names no draw of the frame.
    NoDraw,
    /// The commands' triangle offsets descend, or pass the lists.
    Unordered,
    /// A command lists a triangle of another draw, or one out of order.
    Outside,
}

/// The most workers one flatten or check starts.
const MAX_HOST_WORKERS: usize = 64;

/// Write the triangles of `pieces`, each from its first row, into `out`,
/// which holds exactly their rows, on up to `threads` threads. Every worker
/// writes its own run of rows, and every scalar is its vertex value's `f32`
/// cast, so the table does not depend on the threads. A worker that cannot
/// start leaves its rows to the calling thread.
///
/// Returns whether every row it makes from a raster triangle is finite. A
/// kernel row is copied as its cloud run holds it, and the run says whether
/// it is ([`CloudRun`]).
fn flatten_three_d_triangles(
    pieces: &[TrianglePiece<'_>],
    out: &mut [f32],
    threads: usize,
) -> bool {
    let rows = out.as_chunks_mut::<THREE_D_TRIANGLE_STRIDE>().0;
    let workers = threads
        .min(rows.len() / TRIANGLES_PER_FLATTEN_WORKER)
        .min(MAX_HOST_WORKERS);
    if workers < 2 {
        return flatten_three_d_rows(pieces, 0, rows);
    }
    let per_worker = rows.len().div_ceil(workers);
    let mut missed = Vec::new();
    let mut finite = std::thread::scope(|scope| {
        let mut chunks = rows.chunks_mut(per_worker).enumerate();
        let mine = chunks.next();
        let mut started = Vec::new();
        for (worker, chunk) in chunks {
            let first = worker * per_worker;
            let work = move || flatten_three_d_rows(pieces, first, chunk);
            match spawn_host_worker(scope, worker, work) {
                Ok(handle) => started.push(handle),
                Err(_) => missed.push(worker),
            }
        }
        let mut finite = mine.is_none_or(|(_, chunk)| flatten_three_d_rows(pieces, 0, chunk));
        for handle in started {
            finite &= handle
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        }
        finite
    });
    for worker in missed {
        let first = worker * per_worker;
        let end = first.saturating_add(per_worker).min(rows.len());
        finite &= flatten_three_d_rows(pieces, first, &mut rows[first..end]);
    }
    finite
}

/// Write rows `first..first + rows.len()` of `pieces` into `rows`, and say
/// whether every row it made from a raster triangle is finite.
fn flatten_three_d_rows(
    pieces: &[TrianglePiece<'_>],
    first: usize,
    rows: &mut [[f32; THREE_D_TRIANGLE_STRIDE]],
) -> bool {
    let end = first + rows.len();
    let mut finite = true;
    // The first piece with a row at or after `first`.
    let start = pieces.partition_point(|piece| piece.first + piece.rows.len() <= first);
    for piece in &pieces[start..] {
        if piece.first >= end {
            break;
        }
        let skip = first.saturating_sub(piece.first);
        let take = (end - piece.first).min(piece.rows.len());
        let at = piece.first + skip - first;
        let out = &mut rows[at..at + (take - skip)];
        match piece.rows {
            PieceRows::Raster(triangles) => {
                for (row, triangle) in out.iter_mut().zip(&triangles[skip..take]) {
                    *row = three_d_triangle_row(triangle);
                    finite &= scalars_finite(row);
                }
            }
            PieceRows::Kernel(kernel) => out.copy_from_slice(&kernel[skip..take]),
        }
    }
    finite
}

/// Whether every value is finite: no magnitude's bits reach infinity's (a
/// NaN's pass them). One pass with no early exit, so it vectorizes.
fn scalars_finite(values: &[f32]) -> bool {
    values.iter().fold(0_u32, |largest, value| {
        largest.max(value.to_bits() & 0x7fff_ffff)
    }) < f32::INFINITY.to_bits()
}

/// A triangle's row: each vertex's screen position, `1/w`, NDC depth, world
/// position, normal, colour, uv and opacity, cast to `f32`.
fn three_d_triangle_row(triangle: &RasterTriangle) -> [f32; THREE_D_TRIANGLE_STRIDE] {
    let mut row = [0.0; THREE_D_TRIANGLE_STRIDE];
    for (scalars, vertex) in row
        .as_chunks_mut::<THREE_D_VERTEX_STRIDE>()
        .0
        .iter_mut()
        .zip(&triangle.vertices)
    {
        *scalars = [
            vertex.screen[0] as f32,
            vertex.screen[1] as f32,
            vertex.inverse_w as f32,
            vertex.ndc_z as f32,
            vertex.attributes.world[0] as f32,
            vertex.attributes.world[1] as f32,
            vertex.attributes.world[2] as f32,
            vertex.attributes.normal[0] as f32,
            vertex.attributes.normal[1] as f32,
            vertex.attributes.normal[2] as f32,
            vertex.attributes.color[0] as f32,
            vertex.attributes.color[1] as f32,
            vertex.attributes.color[2] as f32,
            vertex.attributes.color[3] as f32,
            vertex.attributes.uv[0] as f32,
            vertex.attributes.uv[1] as f32,
            vertex.attributes.opacity as f32,
        ];
    }
    row
}

/// Whether every value is finite, checked on up to `threads` threads. A
/// worker that cannot start leaves its values to the calling thread.
fn all_finite_on(values: &[f32], threads: usize) -> bool {
    let workers = threads
        .min(values.len() / SCALARS_PER_CHECK_WORKER)
        .min(MAX_HOST_WORKERS);
    if workers < 2 {
        return values.iter().all(|value| value.is_finite());
    }
    let per_worker = values.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let mut chunks = values.chunks(per_worker);
        let mine = chunks.next().unwrap_or_default();
        let started = chunks
            .enumerate()
            .map(|(worker, chunk)| {
                let work = move || chunk.iter().all(|value| value.is_finite());
                (chunk, spawn_host_worker(scope, worker + 1, work))
            })
            .collect::<Vec<_>>();
        let mut finite = mine.iter().all(|value| value.is_finite());
        for (chunk, handle) in started {
            finite &= match handle {
                Ok(handle) => handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                Err(_) => chunk.iter().all(|value| value.is_finite()),
            };
        }
        finite
    })
}

/// Start `work` on a scoped thread, or say why it could not start.
#[cfg_attr(not(test), allow(unused_variables))]
fn spawn_host_worker<'scope, T: Send + 'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    worker: usize,
    work: impl FnOnce() -> T + Send + 'scope,
) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, T>> {
    #[cfg(test)]
    if worker < MAX_HOST_WORKERS && HOST_WORKERS_REFUSED.get() >> worker & 1 == 1 {
        return Err(std::io::Error::other("worker refused by the test"));
    }
    std::thread::Builder::new().spawn_scoped(scope, work)
}

#[cfg(test)]
thread_local! {
    /// Workers (by bit) that [`spawn_host_worker`] refuses to start on this
    /// thread, so tests can reach the calling thread's fallback.
    static HOST_WORKERS_REFUSED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The runs [`on_host_workers`] has offered to host workers on this
    /// thread, so tests can see the work go to threads (the results cannot
    /// show it). Counting only.
    static HOST_RUNS_OFFERED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn three_d_shader_slab(shader: Shader<'_>) -> [f32; THREE_D_DRAW_F32_STRIDE] {
    let mut slab = [0.0; THREE_D_DRAW_F32_STRIDE];
    if let Shader::Texture {
        shading,
        light_position,
        camera_position,
        ..
    } = shader
    {
        slab[0..3].copy_from_slice(&shading.map(|value| value as f32));
        slab[3..6].copy_from_slice(&light_position.map(|value| value as f32));
        slab[6..9].copy_from_slice(&camera_position.map(|value| value as f32));
    }
    if let Shader::Dot {
        center,
        radius,
        color,
        glow_factor,
        shading,
        to_camera,
        scaled_aa_width,
        light_position,
        camera_position,
    } = shader
    {
        slab[0..3].copy_from_slice(&center.map(|value| value as f32));
        slab[3] = radius as f32;
        slab[4..8].copy_from_slice(&[
            color.r as f32,
            color.g as f32,
            color.b as f32,
            color.a as f32,
        ]);
        slab[8] = glow_factor as f32;
        slab[9..12].copy_from_slice(&shading.map(|value| value as f32));
        slab[12..15].copy_from_slice(&to_camera.map(|value| value as f32));
        slab[15] = scaled_aa_width as f32;
        slab[16..19].copy_from_slice(&light_position.map(|value| value as f32));
        slab[19..22].copy_from_slice(&camera_position.map(|value| value as f32));
    }
    slab
}

/// The half-open pixel span `[floor(min), ceil(max))` of three f32 corner
/// coordinates, exactly as `three_d_pixel_in_triangle_bounds` computes it on
/// the device (f32 min and max are exact, floor and ceil of an f32 are exact).
fn three_d_pixel_span(a: f32, b: f32, c: f32) -> (f32, f32) {
    (a.min(b.min(c)).floor(), a.max(b.max(c)).ceil())
}

/// The first and last (inclusive) tile along one axis whose pixels the span
/// `[lo, hi)` meets, within `0..extent` pixels; `None` when it meets none.
fn three_d_tile_range(lo: f32, hi: f32, extent: u32, tile: u32) -> Option<(usize, usize)> {
    // `lo` and `hi` are integral f32 values; every pixel index below `extent`
    // is exact in f32, so these comparisons are the kernel's.
    let extent_f = extent as f32;
    if !(hi > 0.0 && lo < extent_f && lo < hi) {
        return None;
    }
    let first = if lo <= 0.0 { 0 } else { lo as u32 };
    let end = if hi >= extent_f { extent } else { hi as u32 };
    if first >= end {
        return None;
    }
    Some(((first / tile) as usize, ((end - 1) / tile) as usize))
}

/// The tiles a triangle's f32 pixel span meets ([`three_d_triangle_tiles`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TriangleTiles {
    /// It meets no pixel of the frame.
    None,
    /// Its first and last (inclusive) tile column, then row. Each is below
    /// the frame's `u32` width or height.
    Meets([u32; 4]),
    /// A corner coordinate is missing from the rows or not finite.
    Refused,
}

/// Triangle `triangle`'s tiles in a frame of `width` x `height` pixels in
/// `tile`-pixel tiles, from its corners in `triangles`.
fn three_d_tiles_of_triangle(
    triangles: &[f32],
    triangle: usize,
    [width, height, tile]: [u32; 3],
) -> TriangleTiles {
    let corner = |index: usize, axis: usize| {
        triangle
            .checked_mul(THREE_D_TRIANGLE_STRIDE)
            .and_then(|base| triangles.get(base + index * THREE_D_VERTEX_STRIDE + axis))
            .copied()
            .filter(|value| value.is_finite())
    };
    let (Some(x0), Some(x1), Some(x2), Some(y0), Some(y1), Some(y2)) = (
        corner(0, 0),
        corner(1, 0),
        corner(2, 0),
        corner(0, 1),
        corner(1, 1),
        corner(2, 1),
    ) else {
        return TriangleTiles::Refused;
    };
    let (x_lo, x_hi) = three_d_pixel_span(x0, x1, x2);
    let (y_lo, y_hi) = three_d_pixel_span(y0, y1, y2);
    match (
        three_d_tile_range(x_lo, x_hi, width, tile),
        three_d_tile_range(y_lo, y_hi, height, tile),
    ) {
        // A tile index is below its axis's `u32` pixel extent.
        (Some((col_lo, col_hi)), Some((row_lo, row_hi))) => {
            TriangleTiles::Meets([col_lo, col_hi, row_lo, row_hi].map(|index| index as u32))
        }
        _ => TriangleTiles::None,
    }
}

/// The tiles each dot of a frame's clouds was binned to as its true dot's
/// draw ([`FlatThreeDFrame::derive_over`]): every triangle's slab, and each cloud
/// run's first slab and its dots' bounds, in slab order. A cloud's draw is
/// binned to the union of its dots' tiles, and each dot's triangles keep to
/// its own there, so every tile lists them as their true dots' draws did.
#[derive(Debug, Clone, Copy)]
struct DotTiles<'a> {
    triangle_slabs: &'a [u32],
    runs: &'a [(usize, &'a [Option<[f64; 4]>])],
}

/// The tiles a cloud triangle's dot was binned to (first and last column,
/// then row; `None` for none), or `Err` for a triangle of no cloud.
type DotBinned = Result<Option<[u32; 4]>, ()>;

impl DotTiles<'_> {
    /// The tiles triangle `triangle`'s dot was binned to ([`DotBinned`]); a
    /// triangle of no cloud keeps to its draw's bins.
    fn of(&self, triangle: usize, dims: [u32; 3]) -> DotBinned {
        let slab = *self.triangle_slabs.get(triangle).ok_or(())? as usize;
        let run = self.runs.partition_point(|&(first, _)| first <= slab);
        let (first, bounds) = *self.runs.get(run.wrapping_sub(1)).ok_or(())?;
        let dot = *bounds.get(slab - first).ok_or(())?;
        // Bounds that are not finite were refused with their cloud's.
        Ok(dot
            .filter(|bounds| bounds.iter().all(|value| value.is_finite()))
            .and_then(|bounds| three_d_bin_rectangle(bounds, dims[0], dims[1], dims[2])))
    }
}

/// `tiles` within `binned`, the tiles of its triangle's dot: what its true
/// dot's draw would list it in. A dot binned nowhere lists nothing, as its
/// draw met no band, so a refused corner there refuses nothing.
fn three_d_tiles_within(tiles: TriangleTiles, binned: Option<[u32; 4]>) -> TriangleTiles {
    match (tiles, binned) {
        (TriangleTiles::Meets([col_lo, col_hi, row_lo, row_hi]), Some(binned)) => {
            let met = [
                col_lo.max(binned[0]),
                col_hi.min(binned[1]),
                row_lo.max(binned[2]),
                row_hi.min(binned[3]),
            ];
            if met[0] <= met[1] && met[2] <= met[3] {
                TriangleTiles::Meets(met)
            } else {
                TriangleTiles::None
            }
        }
        (TriangleTiles::Refused, Some(_)) => TriangleTiles::Refused,
        (TriangleTiles::None, _) | (_, None) => TriangleTiles::None,
    }
}

/// Every triangle's tiles, by triangle index, for each triangle the rows
/// hold a part of, on `workers` runs of about equal triangle counts; a dot
/// cloud's triangles within their dots' tiles (`within`). The tile lists
/// read a triangle's tiles here at both of their passes, in each band that
/// lists its draw, rather than its corners from its row each time.
fn three_d_triangle_tiles(
    triangles: &[f32],
    dims: [u32; 3],
    workers: usize,
    within: Option<DotTiles<'_>>,
) -> Vec<TriangleTiles> {
    let count = triangles.len().div_ceil(THREE_D_TRIANGLE_STRIDE);
    let mut tiles = vec![TriangleTiles::None; count];
    let per_run = count.div_ceil(workers.max(1)).max(1);
    let slots = tiles
        .chunks_mut(per_run)
        .map(|run| std::sync::Mutex::new(Some(run)))
        .collect::<Vec<_>>();
    on_host_workers(slots.len(), |index| {
        let taken = slots[index]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(run) = taken else {
            return;
        };
        // A dot's triangles are consecutive: its tiles are found once.
        let mut last: Option<(u32, DotBinned)> = None;
        for (offset, entry) in run.iter_mut().enumerate() {
            let triangle = index * per_run + offset;
            *entry = three_d_tiles_of_triangle(triangles, triangle, dims);
            let Some(within) = within else {
                continue;
            };
            let slab = within.triangle_slabs.get(triangle).copied();
            let binned = match (last, slab) {
                (Some((seen, binned)), Some(slab)) if seen == slab => binned,
                _ => {
                    let binned = within.of(triangle, dims);
                    last = slab.map(|slab| (slab, binned));
                    binned
                }
            };
            if let Ok(binned) = binned {
                *entry = three_d_tiles_within(*entry, binned);
            }
        }
    });
    drop(slots);
    tiles
}

/// A draw of at least this many triangles is listed from each band's own
/// triangles ([`BandTriangles`]) rather than from all of its own: a dot
/// cloud's draw, met by every band, holds every dot's triangles.
const LISTED_DRAW_TRIANGLES: u32 = 1024;

/// A tile-list band's triangles of the frame's long draws (each of at least
/// [`LISTED_DRAW_TRIANGLES`]): those whose tiles meet its rows, in triangle
/// order, as one list a triangle worker; and the long draws that refuse, a
/// corner missing or not finite, in draw order.
struct BandTriangles<'a> {
    lists: Vec<&'a [u32]>,
    refused: &'a [usize],
}

/// Each worker's lists of the long draws' triangles, band by band, and the
/// long draws that refuse ([`BandTriangles`]), on up to `workers` runs of
/// about equal triangle counts.
fn three_d_band_triangles(
    tiles: &[TriangleTiles],
    ranges: &[[u32; THREE_D_DRAW_U32_STRIDE]],
    bands: &[std::ops::Range<usize>],
    cols: usize,
    workers: usize,
) -> (Vec<Vec<Vec<u32>>>, Vec<usize>) {
    // Each long draw and its triangles in the rows; the frame's triangle
    // ranges ascend. A draw past the rows refuses, a corner missing.
    let mut beyond = Vec::new();
    let long = ranges
        .iter()
        .enumerate()
        .filter(|(_, range)| range[1] >= LISTED_DRAW_TRIANGLES)
        .map(|(draw, range)| {
            let last = range[0].saturating_add(range[1]);
            if last as usize > tiles.len() {
                beyond.push(draw);
            }
            let held = |index: u32| index.min(u32::try_from(tiles.len()).unwrap_or(u32::MAX));
            (draw, held(range[0]), held(last))
        })
        .collect::<Vec<_>>();
    if long.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut band_of_row = Vec::new();
    for (band, tiles) in bands.iter().enumerate() {
        let rows = tiles.end.div_ceil(cols.max(1)) - tiles.start / cols.max(1);
        band_of_row.extend(std::iter::repeat_n(band, rows));
    }
    // A long draw's triangle `at` of all theirs, counted in draw order.
    let mut ends = Vec::with_capacity(long.len());
    let mut total = 0_usize;
    for &(_, first, last) in &long {
        total += (last - first) as usize;
        ends.push(total);
    }
    let per_run = total.div_ceil(workers.max(1)).max(1);
    let runs = total.div_ceil(per_run);
    let made = on_host_workers(runs, |run| {
        let mut lists = vec![Vec::new(); bands.len()];
        let mut refused = Vec::new();
        let (start, end) = (run * per_run, total.min((run + 1) * per_run));
        let mut draw = ends.partition_point(|&end| end <= start);
        let mut at = start;
        while at < end && draw < long.len() {
            let (index, first, last) = long[draw];
            let before = ends[draw] - (last - first) as usize;
            let to = end.min(ends[draw]);
            for triangle in first + (at - before) as u32..first + (to - before) as u32 {
                match tiles.get(triangle as usize) {
                    Some(&TriangleTiles::Meets([_, _, row_lo, row_hi])) => {
                        let (Some(&lo), Some(&hi)) = (
                            band_of_row.get(row_lo as usize),
                            band_of_row.get(row_hi as usize),
                        ) else {
                            continue;
                        };
                        for list in &mut lists[lo..=hi] {
                            list.push(triangle);
                        }
                    }
                    Some(TriangleTiles::None) => {}
                    Some(TriangleTiles::Refused) | None => {
                        if refused.last() != Some(&index) {
                            refused.push(index);
                        }
                    }
                }
            }
            at = to;
            draw += 1;
        }
        (lists, refused)
    });
    let mut lists = Vec::with_capacity(made.len());
    let mut refused = beyond;
    for (run_lists, run_refused) in made {
        lists.push(run_lists);
        refused.extend(run_refused);
    }
    refused.sort_unstable();
    refused.dedup();
    (lists, refused)
}

/// Each tile command's triangle list (see [`FlatThreeDFrame`]).
///
/// The kernel runs both of its per-triangle tests (the supersampling boundary
/// and the shading pass) only for pixels inside the triangle's f32 pixel
/// span, `three_d_pixel_in_triangle_bounds`. A triangle whose span misses
/// every pixel of a tile therefore changes nothing there and is left out of
/// that tile's lists. The kept triangles stay in their draw's order, and the
/// tile's draws are `tile_draws` unchanged, so every pixel sees the same
/// sequence of triangles that can touch it as with whole draws.
///
/// The lists are built on up to `threads` threads, each taking a band of
/// whole tile rows ([`three_d_tile_bands`]). The commands are laid out tile
/// by tile, so a band's commands, and their lists, are one run of each
/// array. Each triangle's tiles are found first, once, from its corners, on
/// as many runs as there are bands ([`three_d_triangle_tiles`]). Each band
/// visits the draws its tiles list in draw order and counts its lists; once
/// every band's are counted and the total is checked, each writes its lists
/// and offsets in place. A draw whose tiles lie in two
/// bands is visited by both, each listing its triangles in its own tiles
/// only. A command is one draw's, so its list is that draw's triangles in
/// order whichever band builds it. The refusals are one thread's: a
/// malformed tile command first, in tile order; then the first in draw order
/// of a draw's refusals, which every band listing the draw meets alike; then
/// an offset past `u32`. The arrays and every refusal do not depend on the
/// threads.
#[cfg(test)]
fn three_d_tile_triangles(
    triangles: &[f32],
    draw_u32: &[u32],
    tile_offsets: &[u32],
    tile_draws: &[u32],
    dims: [u32; 3],
    bins: TriangleBins,
    threads: usize,
) -> Result<(Vec<u32>, Vec<u32>), MetalError> {
    three_d_tile_triangles_within(
        triangles,
        draw_u32,
        tile_offsets,
        tile_draws,
        dims,
        bins,
        threads,
        None,
    )
}

/// [`three_d_tile_triangles`], with a frame's dot clouds' triangles each
/// within its dot's tiles (`within`, [`DotTiles`]). A band lists a long draw
/// (a cloud's) from its own triangles of it ([`BandTriangles`]): the same
/// lists, and the same refusals, as visiting all of the draw's.
#[allow(clippy::too_many_arguments)]
fn three_d_tile_triangles_within(
    triangles: &[f32],
    draw_u32: &[u32],
    tile_offsets: &[u32],
    tile_draws: &[u32],
    dims: [u32; 3],
    bins: TriangleBins,
    threads: usize,
    within: Option<DotTiles<'_>>,
) -> Result<(Vec<u32>, Vec<u32>), MetalError> {
    let ranges = draw_u32.as_chunks::<THREE_D_DRAW_U32_STRIDE>().0;
    let tile_count = tile_offsets.len().saturating_sub(1);
    for tile_index in 0..tile_count {
        for &draw in three_d_tile_commands(tile_offsets, tile_draws, tile_index)? {
            if draw as usize >= ranges.len() {
                return Err(MetalError::Layout("3D tile command names no draw"));
            }
        }
    }
    // Every tile's commands are in range, so the offsets never decrease.
    let listed = match (tile_offsets.first(), tile_offsets.get(tile_count)) {
        (Some(&first), Some(&end)) if tile_count > 0 => first as usize..end as usize,
        _ => 0..0,
    };
    let triangle_count = ranges
        .iter()
        .fold(0_usize, |sum, range| sum.saturating_add(range[1] as usize));
    let workers = threads
        .min(triangle_count / TRIANGLES_PER_TILE_WORKER)
        .min(MAX_HOST_WORKERS);
    let cols = dims[0].div_ceil(dims[2]) as usize;
    let bands = three_d_tile_bands(tile_offsets, cols, workers);
    let tiles = match bins {
        TriangleBins::PerTile => three_d_triangle_tiles(triangles, dims, workers, within),
        TriangleBins::Whole => Vec::new(),
    };
    let (band_lists, long_refused) = match bins {
        TriangleBins::PerTile => three_d_band_triangles(&tiles, ranges, &bands, cols, workers),
        TriangleBins::Whole => (Vec::new(), Vec::new()),
    };
    let band_triangles = |band: usize| BandTriangles {
        lists: band_lists
            .iter()
            .filter_map(|lists| lists.get(band).map(Vec::as_slice))
            .collect(),
        refused: &long_refused,
    };

    // Each band's per-command counts and their total; a refusal with its
    // draw. The first in draw order is the one refused.
    type Counted = Result<(TileBand, Vec<usize>, usize), (usize, MetalError)>;
    let counted = on_host_workers(bands.len(), |index| -> Counted {
        let band = TileBand::new(tile_offsets, tile_draws, bands[index].clone());
        let mut counts = vec![0_usize; band.commands.len()];
        band.visit(
            &tiles,
            &band_triangles(index),
            ranges,
            dims,
            bins,
            |command, span| {
                counts[command] = counts[command].saturating_add(span.len());
            },
        )?;
        let total = counts
            .iter()
            .fold(0_usize, |sum, &count| sum.saturating_add(count));
        Ok((band, counts, total))
    });
    let mut refused: Option<(usize, MetalError)> = None;
    let mut counted_bands = Vec::with_capacity(counted.len());
    for band in counted {
        match band {
            Ok(band) => counted_bands.push(band),
            Err((draw, error)) => {
                if refused.as_ref().is_none_or(|(first, _)| draw < *first) {
                    refused = Some((draw, error));
                }
            }
        }
    }
    if let Some((_, error)) = refused {
        return Err(error);
    }
    let total = counted_bands
        .iter()
        .fold(0_usize, |sum, band| sum.saturating_add(band.2));
    let total_u32 =
        u32::try_from(total).map_err(|_| MetalError::SizeOverflow("3D tile triangle offset"))?;

    // Command `c`'s offsets are `offsets[c]` and `offsets[c + 1]`: the
    // commands before the first tile's list nothing, so theirs are zero, and
    // those after the last tile's are the total. Every band writes its own.
    let mut offsets = vec![0_u32; tile_draws.len() + 1];
    let mut flat = vec![0_u32; total];
    {
        let (_, mut offsets_left) = offsets.split_at_mut(listed.start + 1);
        let mut flat_left = flat.as_mut_slice();
        let mut slots = Vec::with_capacity(counted_bands.len());
        let mut base = 0_usize;
        for (band, _, band_total) in &counted_bands {
            let (band_offsets, rest) =
                std::mem::take(&mut offsets_left).split_at_mut(band.commands.len());
            offsets_left = rest;
            let (band_flat, rest) = std::mem::take(&mut flat_left).split_at_mut(*band_total);
            flat_left = rest;
            slots.push(std::sync::Mutex::new(Some((base, band_offsets, band_flat))));
            base += band_total;
        }
        offsets_left.fill(total_u32);
        // Within the checked total: no band refuses now.
        on_host_workers(counted_bands.len(), |index| {
            let (band, counts, _) = &counted_bands[index];
            let taken = slots[index]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            let Some((base, band_offsets, band_flat)) = taken else {
                return Err(MetalError::Layout("3D tile band written twice"));
            };
            let mut cursors = Vec::with_capacity(counts.len());
            let mut end = 0_usize;
            for (offset, &count) in band_offsets.iter_mut().zip(counts) {
                cursors.push(end);
                end += count;
                *offset = (base + end) as u32;
            }
            band.visit(
                &tiles,
                &band_triangles(index),
                ranges,
                dims,
                bins,
                |command, span| {
                    let cursor = &mut cursors[command];
                    for triangle in span {
                        band_flat[*cursor] = triangle;
                        *cursor += 1;
                    }
                },
            )
            .map_err(|(_, error)| error)
        })
        .into_iter()
        .collect::<Result<(), MetalError>>()?;
    }
    Ok((offsets, flat))
}

/// Tile `tile_index`'s commands: the draws it lists, in order.
fn three_d_tile_commands<'a>(
    tile_offsets: &[u32],
    tile_draws: &'a [u32],
    tile_index: usize,
) -> Result<&'a [u32], MetalError> {
    let lo = tile_offsets[tile_index] as usize;
    let hi = tile_offsets[tile_index + 1] as usize;
    tile_draws
        .get(lo..hi)
        .ok_or(MetalError::Layout("3D tile command range"))
}

/// A band of whole tile rows ([`three_d_tile_triangles`]): its tiles, their
/// commands, and the draws they list, in draw order.
struct TileBand {
    tiles: std::ops::Range<usize>,
    commands: std::ops::Range<usize>,
    /// Each command as `draw << 32 | command`, the command counted from
    /// `commands.start`: in draw order, and a draw's in command order.
    pairs: Vec<u64>,
    /// Each command's tile, counted from `tiles.start`.
    tile_of_command: Vec<usize>,
}

impl TileBand {
    /// The band of `tiles`, whose commands are in range.
    fn new(tile_offsets: &[u32], tile_draws: &[u32], tiles: std::ops::Range<usize>) -> Self {
        let commands = if tiles.is_empty() {
            0..0
        } else {
            tile_offsets[tiles.start] as usize..tile_offsets[tiles.end] as usize
        };
        let mut pairs = Vec::with_capacity(commands.len());
        let mut tile_of_command = Vec::with_capacity(commands.len());
        for tile_index in tiles.clone() {
            let lo = tile_offsets[tile_index] as usize;
            let hi = tile_offsets[tile_index + 1] as usize;
            for &draw in &tile_draws[lo..hi] {
                // A command index is below `u32::MAX`: the offsets are `u32`.
                pairs.push((u64::from(draw) << 32) | tile_of_command.len() as u64);
                tile_of_command.push(tile_index - tiles.start);
            }
        }
        pairs.sort_unstable();
        Self {
            tiles,
            commands,
            pairs,
            tile_of_command,
        }
    }

    /// Visit its lists in list order: draw by draw, and within a draw run by
    /// run of its consecutive triangles that meet the same tiles, the
    /// commands of the tiles their f32 pixel span meets with the run
    /// (`PerTile`, each triangle's tiles in `tiles`, by triangle index), or
    /// the draw's whole range at each of its commands (`Whole`, `tiles`
    /// unread). A command gets each triangle once, in order, as it would
    /// visited one at a time. A command is named counting from
    /// `commands.start`. A refusal names its draw, the first in draw order
    /// the band lists; a draw refuses alike in every band. A long draw's
    /// triangles are the band's own of it (`band`): the ones whose tiles
    /// meet its rows, the only ones visiting them all would list here.
    fn visit(
        &self,
        tiles: &[TriangleTiles],
        band: &BandTriangles<'_>,
        ranges: &[[u32; THREE_D_DRAW_U32_STRIDE]],
        [width, _, tile]: [u32; 3],
        bins: TriangleBins,
        mut visit: impl FnMut(usize, std::ops::Range<u32>),
    ) -> Result<(), (usize, MetalError)> {
        let cols = width.div_ceil(tile) as usize;
        // Its rows; the band starts at a row's first tile.
        let rows = self
            .tiles
            .start
            .checked_div(cols)
            .map_or(0..0, |first| first..self.tiles.end.div_ceil(cols));
        // Each of its tiles' command in the current draw, `usize::MAX` for
        // none. A draw listed twice in a tile lists in its last command, as
        // the draw's pairs in tile order would.
        let mut command_of_tile = match bins {
            TriangleBins::PerTile => vec![usize::MAX; self.tiles.len()],
            TriangleBins::Whole => Vec::new(),
        };
        let command = |pair: u64| (pair & u64::from(u32::MAX)) as usize;
        for pairs in self.pairs.chunk_by(|a, b| a >> 32 == b >> 32) {
            let draw = (pairs[0] >> 32) as usize;
            let [first, count, ..] = ranges[draw];
            let last = first
                .checked_add(count)
                .ok_or((draw, MetalError::SizeOverflow("3D draw triangle range")))?;
            if bins == TriangleBins::Whole {
                for &pair in pairs {
                    visit(command(pair), first..last);
                }
                continue;
            }
            let long = count >= LISTED_DRAW_TRIANGLES;
            if long && band.refused.binary_search(&draw).is_ok() {
                // As visiting all of its triangles meets the refused one.
                return Err((draw, MetalError::Layout("3D triangle corner")));
            }
            for &pair in pairs {
                command_of_tile[self.tile_of_command[command(pair)]] = command(pair);
            }
            // The run `run` of the draw's triangles, which meet the same
            // tiles `range` (a billboard's two, a grid quad's): each of
            // their commands lists the run's triangles in order, as visiting
            // them one at a time would.
            let mut visit_run = |range: [u32; 4], run: std::ops::Range<u32>| {
                let [col_lo, col_hi, row_lo, row_hi] = range.map(|index| index as usize);
                for row in row_lo.max(rows.start)..(row_hi + 1).min(rows.end) {
                    let row_base = row * cols - self.tiles.start;
                    for col in col_lo..=col_hi {
                        let Some(&command) = command_of_tile.get(row_base + col) else {
                            continue;
                        };
                        if command != usize::MAX {
                            visit(command, run.clone());
                        }
                    }
                }
            };
            if long {
                // The band's own triangles of the draw, every one meeting
                // tiles: a run is of consecutive triangles.
                for list in &band.lists {
                    let lo = list.partition_point(|&triangle| triangle < first);
                    let hi = list.partition_point(|&triangle| triangle < last);
                    let listed = &list[lo..hi];
                    let mut at = 0;
                    while at < listed.len() {
                        let triangle = listed[at];
                        let Some(&TriangleTiles::Meets(range)) = tiles.get(triangle as usize)
                        else {
                            at += 1;
                            continue;
                        };
                        let mut end = at + 1;
                        while end < listed.len()
                            && listed[end] == listed[end - 1] + 1
                            && tiles.get(listed[end] as usize) == Some(&TriangleTiles::Meets(range))
                        {
                            end += 1;
                        }
                        visit_run(range, triangle..listed[end - 1] + 1);
                        at = end;
                    }
                }
            } else {
                let mut triangle = first;
                while triangle < last {
                    // A triangle past the rows has a corner missing from them.
                    let range = match tiles.get(triangle as usize) {
                        Some(&TriangleTiles::Meets(range)) => range,
                        Some(TriangleTiles::None) => {
                            triangle += 1;
                            continue;
                        }
                        Some(TriangleTiles::Refused) | None => {
                            return Err((draw, MetalError::Layout("3D triangle corner")));
                        }
                    };
                    let mut end = triangle + 1;
                    while end < last
                        && tiles.get(end as usize) == Some(&TriangleTiles::Meets(range))
                    {
                        end += 1;
                    }
                    visit_run(range, triangle..end);
                    triangle = end;
                }
            }
            for &pair in pairs {
                command_of_tile[self.tile_of_command[command(pair)]] = usize::MAX;
            }
        }
        Ok(())
    }
}

/// The tiles in bands of whole tile rows, one a tile-list worker: up to
/// `workers` bands of about equal command counts, in order and covering
/// every tile; one band of every tile when `workers` is under 2. The tiles'
/// commands are in range.
fn three_d_tile_bands(
    tile_offsets: &[u32],
    cols: usize,
    workers: usize,
) -> Vec<std::ops::Range<usize>> {
    let tile_count = tile_offsets.len().saturating_sub(1);
    let rows = if cols == 0 {
        0
    } else {
        tile_count.div_ceil(cols)
    };
    let workers = workers.min(rows);
    if workers < 2 {
        // One band of every tile.
        return std::iter::once(0..tile_count).collect();
    }
    // The commands of the tiles before `tile_index`.
    let before = |tile_index: usize| (tile_offsets[tile_index] - tile_offsets[0]) as usize;
    let commands = before(tile_count);
    let mut bands = Vec::with_capacity(workers);
    let mut start = 0_usize;
    for row in 1..rows {
        let end = row * cols;
        if bands.len() + 1 < workers
            && before(end).saturating_mul(workers) >= commands.saturating_mul(bands.len() + 1)
        {
            bands.push(start..end);
            start = end;
        }
    }
    bands.push(start..tile_count);
    bands
}

/// `work` for each of `runs` runs, in run order: the first on the calling
/// thread and each other on a host worker ([`spawn_host_worker`]); a run
/// whose worker cannot start is the calling thread's too.
fn on_host_workers<T: Send>(runs: usize, work: impl Fn(usize) -> T + Sync) -> Vec<T> {
    if runs < 2 {
        return (0..runs).map(work).collect();
    }
    #[cfg(test)]
    HOST_RUNS_OFFERED.set(HOST_RUNS_OFFERED.get() + (runs - 1));
    let work = &work;
    let mut done = std::thread::scope(|scope| {
        let mut started = Vec::with_capacity(runs - 1);
        let mut missed = Vec::new();
        for run in 1..runs {
            match spawn_host_worker(scope, run, move || work(run)) {
                Ok(handle) => started.push((run, handle)),
                Err(_) => missed.push(run),
            }
        }
        let mut done = Vec::with_capacity(runs);
        done.push((0, work(0)));
        for run in missed {
            done.push((run, work(run)));
        }
        for (run, handle) in started {
            match handle.join() {
                Ok(value) => done.push((run, value)),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        done
    });
    done.sort_unstable_by_key(|&(run, _)| run);
    done.into_iter().map(|(_, value)| value).collect()
}

/// `work` for each of `tasks` tasks, in task order, on the calling thread
/// and up to `workers - 1` host workers ([`spawn_host_worker`]). Each takes
/// the next task none has taken until none is left, so a thread the system
/// holds back delays only the task it holds, not a share fixed in advance.
/// Which thread does a task does not change its result; a worker that
/// cannot start leaves its tasks to the others.
fn on_host_workers_pulling<T: Send>(
    tasks: usize,
    workers: usize,
    work: impl Fn(usize) -> T + Sync,
) -> Vec<T> {
    let workers = workers.min(tasks);
    if workers < 2 {
        return (0..tasks).map(work).collect();
    }
    #[cfg(test)]
    HOST_RUNS_OFFERED.set(HOST_RUNS_OFFERED.get() + (workers - 1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let pull = || {
        let mut done = Vec::new();
        loop {
            let task = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if task >= tasks {
                break done;
            }
            done.push((task, work(task)));
        }
    };
    let mut done = std::thread::scope(|scope| {
        let started = (1..workers)
            .filter_map(|worker| spawn_host_worker(scope, worker, pull).ok())
            .collect::<Vec<_>>();
        let mut done = pull();
        for handle in started {
            match handle.join() {
                Ok(value) => done.extend(value),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        done
    });
    done.sort_unstable_by_key(|&(task, _)| task);
    done.into_iter().map(|(_, value)| value).collect()
}

/// Each tile's draws in draw order, as one CSR: `tile_offsets`, one more
/// than the tiles, and `tile_draws`. A draw is binned to every tile its
/// bounds meet ([`visit_three_d_tiles`]).
///
/// On up to `threads` threads (and [`MAX_BIN_WORKERS`]), each binning a run
/// of whole draws, at least [`DRAWS_PER_BIN_WORKER`], into lists of its own.
/// Bands of whole tile rows, as many as the runs ([`three_d_tile_bands`]),
/// then lay the runs' lists out tile by tile in run order, each band into
/// its own part of `tile_draws`, so a tile's draws are in draw order
/// whichever run binned them: the tables of one thread. The refusal is one
/// thread's too: the first draw's whose bounds are refused, then an
/// overflowing count, total or offset, then a draw index past `u32`.
fn stable_three_d_bins(
    bounds: &[Option<[f64; 4]>],
    width: u32,
    height: u32,
    tile: u32,
    threads: usize,
) -> Result<(Vec<u32>, Vec<u32>), MetalError> {
    let cols = width.div_ceil(tile) as usize;
    let rows = height.div_ceil(tile) as usize;
    let tile_count = cols
        .checked_mul(rows)
        .ok_or(MetalError::SizeOverflow("3D tile count"))?;
    let workers = threads
        .min(bounds.len() / DRAWS_PER_BIN_WORKER)
        .clamp(1, MAX_BIN_WORKERS);
    let per_worker = bounds.len().div_ceil(workers).max(1);
    let runs = bounds.len().div_ceil(per_worker).max(1);
    let run_draws = |run: usize| run * per_worker..bounds.len().min((run + 1) * per_worker);

    // Each run's count of draws in each tile; the first refusal in run order
    // is the first in draw order.
    let counted = on_host_workers(runs, |run| {
        let mut counts = vec![0_usize; tile_count];
        for &draw_bounds in &bounds[run_draws(run)] {
            visit_three_d_tiles(draw_bounds, width, height, tile, |index| {
                counts[index] = counts[index]
                    .checked_add(1)
                    .ok_or(MetalError::SizeOverflow("3D tile command count"))?;
                Ok(())
            })?;
        }
        Ok(counts)
    })
    .into_iter()
    .collect::<Result<Vec<_>, MetalError>>()?;

    let mut tile_offsets = Vec::with_capacity(tile_count + 1);
    tile_offsets.push(0);
    let mut total = 0usize;
    for index in 0..tile_count {
        let count = counted
            .iter()
            .try_fold(0_usize, |sum, counts| sum.checked_add(counts[index]))
            .ok_or(MetalError::SizeOverflow("3D tile command count"))?;
        total = total
            .checked_add(count)
            .ok_or(MetalError::SizeOverflow("3D tile command total"))?;
        tile_offsets.push(
            u32::try_from(total).map_err(|_| MetalError::SizeOverflow("3D tile command offset"))?,
        );
    }

    // Each run's draws, tile by tile, each tile's in draw order. Its bounds
    // were binned above without a refusal, so binning them again makes none.
    // With each tile's start in them.
    let binned = on_host_workers(runs, |run| {
        let counts = &counted[run];
        let mut cursors = Vec::with_capacity(tile_count);
        let mut end = 0_usize;
        for &count in counts {
            cursors.push(end);
            end += count;
        }
        let starts = cursors.clone();
        let mut draws = vec![0_u32; end];
        let first = run * per_worker;
        for (draw, &draw_bounds) in (first..).zip(&bounds[run_draws(run)]) {
            let draw =
                u32::try_from(draw).map_err(|_| MetalError::SizeOverflow("3D draw index"))?;
            visit_three_d_tiles(draw_bounds, width, height, tile, |index| {
                let cursor = cursors[index];
                draws[cursor] = draw;
                cursors[index] = cursor + 1;
                Ok(())
            })?;
        }
        Ok((draws, starts))
    })
    .into_iter()
    .collect::<Result<Vec<_>, MetalError>>()?;

    // A band's tiles' draws are one run of `tile_draws`.
    let mut tile_draws = vec![0_u32; total];
    let bands = three_d_tile_bands(&tile_offsets, cols, runs);
    let mut left = tile_draws.as_mut_slice();
    let mut slots = Vec::with_capacity(bands.len());
    for band in &bands {
        let listed = (tile_offsets[band.end] - tile_offsets[band.start]) as usize;
        let (mine, rest) = std::mem::take(&mut left).split_at_mut(listed);
        left = rest;
        slots.push(std::sync::Mutex::new(Some(mine)));
    }
    on_host_workers(bands.len(), |index| {
        let taken = slots[index]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(out) = taken else {
            return;
        };
        let mut at = 0_usize;
        for tile_index in bands[index].clone() {
            for ((draws, starts), counts) in binned.iter().zip(&counted) {
                let (start, count) = (starts[tile_index], counts[tile_index]);
                out[at..at + count].copy_from_slice(&draws[start..start + count]);
                at += count;
            }
        }
    });
    drop(slots);
    Ok((tile_offsets, tile_draws))
}

fn visit_three_d_tiles(
    bounds: Option<[f64; 4]>,
    width: u32,
    height: u32,
    tile: u32,
    mut visit: impl FnMut(usize) -> Result<(), MetalError>,
) -> Result<(), MetalError> {
    let Some(bounds) = bounds else {
        return Ok(());
    };
    if bounds.iter().any(|value| !value.is_finite()) {
        return Err(MetalError::Layout("non-finite 3D draw bounds"));
    }
    let cols = width.div_ceil(tile) as usize;
    let rows = height.div_ceil(tile) as usize;
    let candidate = |minimum: f64, maximum: f64, cells: usize| {
        let scale = f64::from(tile);
        let lo = (minimum / scale).floor() - 1.0;
        let hi = (maximum / scale).ceil() + 1.0;
        let clamp = |value: f64| {
            if value <= 0.0 {
                0
            } else if value >= cells as f64 {
                cells
            } else {
                value as usize
            }
        };
        clamp(lo)..clamp(hi)
    };
    let xs = candidate(bounds[0], bounds[2], cols);
    let ys = candidate(bounds[1], bounds[3], rows);
    for y in ys {
        for x in xs.clone() {
            let x0 = (x as u32).saturating_mul(tile);
            let y0 = (y as u32).saturating_mul(tile);
            let rectangle = [
                x0,
                y0,
                x0.saturating_add(tile).min(width),
                y0.saturating_add(tile).min(height),
            ];
            if bounds[2] >= f64::from(rectangle[0])
                && bounds[3] >= f64::from(rectangle[1])
                && bounds[0] <= f64::from(rectangle[2])
                && bounds[1] <= f64::from(rectangle[3])
            {
                visit(y * cols + x)?;
            }
        }
    }
    Ok(())
}

/// The tiles finite `bounds` (`[x_lo, y_lo, x_hi, y_hi]` pixels) are binned
/// to ([`visit_three_d_tiles`]): every tile whose closed pixel rectangle
/// meets them, as the first and last (inclusive) column, then row; `None`
/// for none. A tile is met when both its column's span and its row's are,
/// and each axis's met spans are consecutive (a later tile's span starts and
/// ends no earlier), so the tiles met are one rectangle.
fn three_d_bin_rectangle(bounds: [f64; 4], width: u32, height: u32, tile: u32) -> Option<[u32; 4]> {
    let axis = |minimum: f64, maximum: f64, extent: u32| {
        let cells = extent.div_ceil(tile) as usize;
        let scale = f64::from(tile);
        let lo = (minimum / scale).floor() - 1.0;
        let hi = (maximum / scale).ceil() + 1.0;
        let clamp = |value: f64| {
            if value <= 0.0 {
                0
            } else if value >= cells as f64 {
                cells
            } else {
                value as usize
            }
        };
        let mut met = (clamp(lo)..clamp(hi)).filter(|&cell| {
            let start = (cell as u32).saturating_mul(tile);
            let end = start.saturating_add(tile).min(extent);
            maximum >= f64::from(start) && minimum <= f64::from(end)
        });
        let first = met.next()?;
        Some([first, met.next_back().unwrap_or(first)].map(|cell| cell as u32))
    };
    let [col_lo, col_hi] = axis(bounds[0], bounds[2], width)?;
    let [row_lo, row_hi] = axis(bounds[1], bounds[3], height)?;
    Some([col_lo, col_hi, row_lo, row_hi])
}

/// The union of two draws' bounds; bounds that are not finite stay so, for
/// the bins to refuse.
fn union_three_d_bounds(a: Option<[f64; 4]>, b: Option<[f64; 4]>) -> Option<[f64; 4]> {
    match (a, b) {
        (None, bounds) | (bounds, None) => bounds,
        (Some(a), Some(b)) => {
            if a.iter().chain(&b).all(|value| value.is_finite()) {
                Some([
                    a[0].min(b[0]),
                    a[1].min(b[1]),
                    a[2].max(b[2]),
                    a[3].max(b[3]),
                ])
            } else {
                Some([f64::NAN; 4])
            }
        }
    }
}

fn push_segment(
    out: &mut Vec<f32>,
    segment: &Segment,
    config: FrameConfig,
    translate: [f64; 2],
    straight_hint: bool,
) {
    let screen = |point: [f64; 3]| {
        let q = config.map.to_pixel(point[0], point[1]);
        [q[0] + translate[0], q[1] + translate[1]]
    };
    let p0 = screen(segment.p0);
    let p1 = screen(segment.p1);
    let p2 = screen(segment.p2);
    out.extend_from_slice(&[
        p0[0] as f32,
        p0[1] as f32,
        p1[0] as f32,
        p1[1] as f32,
        p2[0] as f32,
        p2[1] as f32,
        segment.s0 as f32,
        segment.s1 as f32,
    ]);

    let total = fmn_geom::arclength::quadratic_arc_length(segment.p0, segment.p1, segment.p2);
    for index in 0..=SEGMENT_ARC_INTERVALS {
        let t = index as f64 / SEGMENT_ARC_INTERVALS as f64;
        let fraction = if total > 0.0 {
            let partial =
                fmn_geom::bezier::partial_quadratic(&[segment.p0, segment.p1, segment.p2], 0.0, t);
            (fmn_geom::arclength::quadratic_arc_length(partial[0], partial[1], partial[2]) / total)
                .clamp(0.0, 1.0)
        } else {
            0.0
        };
        out.push(fraction as f32);
    }
    out.push(
        if crate::stroke::line_approximation_admitted(segment, config.map, straight_hint) {
            1.0
        } else {
            0.0
        },
    );
}

fn scalar_row(slice: &[f32], stride: usize, name: &'static str) -> Result<u32, MetalError> {
    if !slice.len().is_multiple_of(stride) {
        return Err(MetalError::Layout(name));
    }
    u32::try_from(slice.len() / stride).map_err(|_| MetalError::SizeOverflow(name))
}

fn checked_bytes(count: usize, width: usize, name: &'static str) -> Result<usize, MetalError> {
    count
        .checked_mul(width)
        .ok_or(MetalError::SizeOverflow(name))
}

fn nonempty_f32(values: &[f32]) -> &[f32] {
    if values.is_empty() { &[0.0] } else { values }
}

fn nonempty_u32(values: &[u32]) -> &[u32] {
    if values.is_empty() { &[0] } else { values }
}

const fn format_name(format: PixelFormat) -> &'static str {
    match format {
        PixelFormat::Rgba8 => "rgba8",
        PixelFormat::Bgra8 => "bgra8",
        PixelFormat::Rgba16F => "rgba16f",
        PixelFormat::Nv12 => "nv12",
        PixelFormat::P010 => "p010",
    }
}

const fn color_range_name(range: Option<ColorRange>) -> &'static str {
    match range {
        Some(ColorRange::Limited) => "limited",
        Some(ColorRange::Full) => "full",
        None => "none",
    }
}

const fn chroma_siting_name(siting: Option<ChromaSiting>) -> &'static str {
    match siting {
        Some(ChromaSiting::Left) => "left",
        Some(ChromaSiting::Center) => "center",
        None => "none",
    }
}

#[cfg(test)]
mod tests {
    #[cfg(not(target_os = "macos"))]
    use fmn_core::color::LinearRgba;
    use fmn_core::color::Srgb;
    #[cfg(not(target_os = "macos"))]
    use fmn_mobject::Stage;

    use super::*;
    #[cfg(not(target_os = "macos"))]
    use crate::bin::{ScreenMap, Tiling, Viewport};
    use crate::camera::{Camera, CameraConfig};
    use crate::three_d::{
        CloudDot, DotCloudDraw, SurfaceDraw, SurfaceMesh, SurfaceVertex, ThreeDDraw, TrueDotDraw,
    };

    #[test]
    fn the_shader_mirrors_every_host_stride_and_entry_point() {
        for (name, value) in [
            ("SEGMENT_STRIDE", SEGMENT_STRIDE),
            ("SEGMENT_ARC_INTERVALS", SEGMENT_ARC_INTERVALS),
            ("PIECE_STRIDE", PIECE_STRIDE),
            ("JOIN_STRIDE", JOIN_STRIDE),
            ("STATION_STRIDE", STATION_STRIDE),
            ("DRAW_U32_STRIDE", DRAW_U32_STRIDE),
            ("DRAW_F32_STRIDE", DRAW_F32_STRIDE),
            ("STYLE_STRIDE", STYLE_STRIDE),
            ("THREE_D_VERTEX_STRIDE", THREE_D_VERTEX_STRIDE),
            ("THREE_D_TRIANGLE_STRIDE", THREE_D_TRIANGLE_STRIDE),
            ("THREE_D_DRAW_U32_STRIDE", THREE_D_DRAW_U32_STRIDE),
            ("THREE_D_DRAW_F32_STRIDE", THREE_D_DRAW_F32_STRIDE),
            ("THREE_D_TEXTURE_U32_STRIDE", THREE_D_TEXTURE_U32_STRIDE),
            (
                "TRANSFER_TABLE_WORDS_PER_PLANE",
                TRANSFER_TABLE_WORDS_PER_PLANE,
            ),
        ] {
            assert!(
                KERNEL_SOURCE.contains(&format!("#define {name} {value}")),
                "shader is missing the mirrored `{name}` stride"
            );
        }
        for kernel in [
            RASTER_KERNEL,
            THREE_D_KERNEL,
            RGBA8_KERNEL,
            NV12_KERNEL,
            P010_KERNEL,
        ] {
            assert!(
                KERNEL_SOURCE.contains(&format!("kernel void {kernel}(")),
                "shader is missing `{kernel}`"
            );
        }
    }

    /// The per-command lists `three_d_tile_triangles` built before its two
    /// passes, verbatim: the oracle for the flat arrays and the refusals.
    fn three_d_tile_triangles_by_lists(
        triangles: &[f32],
        draw_u32: &[u32],
        tile_offsets: &[u32],
        tile_draws: &[u32],
        [width, height, tile]: [u32; 3],
        bins: TriangleBins,
    ) -> Result<(Vec<u32>, Vec<u32>), MetalError> {
        let cols = width.div_ceil(tile) as usize;
        let ranges = draw_u32.as_chunks::<THREE_D_DRAW_U32_STRIDE>().0;
        let tile_count = tile_offsets.len().saturating_sub(1);
        // The (tile, command) pairs of each draw, in tile order.
        let mut by_draw: Vec<Vec<(usize, usize)>> = vec![Vec::new(); ranges.len()];
        for tile_index in 0..tile_count {
            let lo = tile_offsets[tile_index] as usize;
            let hi = tile_offsets[tile_index + 1] as usize;
            let commands = tile_draws
                .get(lo..hi)
                .ok_or(MetalError::Layout("3D tile command range"))?;
            for (offset, &draw) in commands.iter().enumerate() {
                by_draw
                    .get_mut(draw as usize)
                    .ok_or(MetalError::Layout("3D tile command names no draw"))?
                    .push((tile_index, lo + offset));
            }
        }
        let mut lists: Vec<Vec<u32>> = vec![Vec::new(); tile_draws.len()];
        let mut command_of_tile = vec![usize::MAX; tile_count];
        for (draw, pairs) in by_draw.iter().enumerate() {
            if pairs.is_empty() {
                continue;
            }
            let [first, count, ..] = ranges[draw];
            let last = first
                .checked_add(count)
                .ok_or(MetalError::SizeOverflow("3D draw triangle range"))?;
            if bins == TriangleBins::Whole {
                for &(_, command) in pairs {
                    lists[command].extend(first..last);
                }
                continue;
            }
            for &(tile_index, command) in pairs {
                command_of_tile[tile_index] = command;
            }
            for triangle in first..last {
                let corner = |index: usize, axis: usize| -> Result<f32, MetalError> {
                    triangles
                        .get(
                            triangle as usize * THREE_D_TRIANGLE_STRIDE
                                + index * THREE_D_VERTEX_STRIDE
                                + axis,
                        )
                        .copied()
                        .filter(|value| value.is_finite())
                        .ok_or(MetalError::Layout("3D triangle corner"))
                };
                let (x_lo, x_hi) = three_d_pixel_span(corner(0, 0)?, corner(1, 0)?, corner(2, 0)?);
                let (y_lo, y_hi) = three_d_pixel_span(corner(0, 1)?, corner(1, 1)?, corner(2, 1)?);
                let (Some((col_lo, col_hi)), Some((row_lo, row_hi))) = (
                    three_d_tile_range(x_lo, x_hi, width, tile),
                    three_d_tile_range(y_lo, y_hi, height, tile),
                ) else {
                    continue;
                };
                for row in row_lo..=row_hi {
                    for col in col_lo..=col_hi {
                        let command = command_of_tile[row * cols + col];
                        if command != usize::MAX {
                            lists[command].push(triangle);
                        }
                    }
                }
            }
            for &(tile_index, _) in pairs {
                command_of_tile[tile_index] = usize::MAX;
            }
        }
        let total = lists.iter().map(Vec::len).sum::<usize>();
        let mut offsets = Vec::with_capacity(lists.len() + 1);
        let mut flat = Vec::with_capacity(total);
        offsets.push(0);
        for list in lists {
            flat.extend_from_slice(&list);
            offsets.push(
                u32::try_from(flat.len())
                    .map_err(|_| MetalError::SizeOverflow("3D tile triangle offset"))?,
            );
        }
        Ok((offsets, flat))
    }

    /// Random 3D jobs that stress per-tile triangle lists: a dense
    /// field-like Gouraud grid, glowing and plain dots, and loose triangles
    /// with corners on and a hair off tile edges (both sides of f32
    /// rounding), partly off screen, sub-pixel and depth-tested.
    /// A camera, its meshes, its dots (centre, radius, glow) and fine tile.
    type TileListJob = (Camera, Vec<SurfaceMesh>, Vec<([f64; 3], f64, bool)>, u32);

    fn tile_list_jobs() -> Vec<TileListJob> {
        let mut state = 0x243F_6A88_85A3_08D3_u64;
        let mut unit = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        let mut jobs = Vec::new();
        for (case, &(resolution, samples, fine)) in [
            ((96_u32, 72_u32), 1_u8, 8_u32),
            ((80, 64), 2, 8),
            ((64, 48), 4, 16),
            ((101, 67), 2, 16),
            ((48, 96), 1, 8),
        ]
        .iter()
        .enumerate()
        {
            let camera = Camera::new(CameraConfig {
                resolution,
                samples,
                background: Srgb::from_rgb8(4, 8, 16).to_linear(1.0),
                ..CameraConfig::default()
            })
            .expect("camera");
            let mut meshes = Vec::new();
            // A dense grid over most of the frame, coloured per vertex.
            let (nu, nv) = (24 + case * 3, 18 + case * 2);
            let mut vertices = Vec::new();
            for j in 0..nv {
                for i in 0..nu {
                    let x = -6.5 + 13.0 * i as f64 / (nu - 1) as f64;
                    let y = -3.8 + 7.6 * j as f64 / (nv - 1) as f64;
                    let color = Srgb::from_rgb8(
                        (unit() * 255.0) as u8,
                        (unit() * 255.0) as u8,
                        (unit() * 255.0) as u8,
                    )
                    .to_linear(0.6 + 0.4 * unit());
                    vertices.push(SurfaceVertex::colored([x, y, 0.0], [0.0, 0.0, 1.0], color));
                }
            }
            meshes.push(SurfaceMesh::from_uv_grid(vertices, (nu as u32, nv as u32)).expect("grid"));
            // Loose triangles: random, tiny, huge, partly off screen.
            for _ in 0..40 {
                let scale = [0.02, 0.3, 2.0, 9.0][(unit() * 4.0) as usize % 4];
                let center = [(unit() - 0.5) * 16.0, (unit() - 0.5) * 10.0, unit() - 0.5];
                let corner = |unit: &mut dyn FnMut() -> f64| {
                    [
                        center[0] + (unit() - 0.5) * scale,
                        center[1] + (unit() - 0.5) * scale,
                        center[2],
                    ]
                };
                let color = Srgb::from_rgb8(200, 120, 40).to_linear(0.5 + 0.5 * unit());
                let normal = [0.0, 0.0, 1.0];
                let vertices = vec![
                    SurfaceVertex::colored(corner(&mut unit), normal, color),
                    SurfaceVertex::colored(corner(&mut unit), normal, color),
                    SurfaceVertex::colored(corner(&mut unit), normal, color),
                ];
                meshes.push(SurfaceMesh::new(vertices, vec![0, 1, 2]).expect("triangle"));
            }
            let mut dots = Vec::new();
            for _ in 0..60 {
                dots.push((
                    [(unit() - 0.5) * 15.0, (unit() - 0.5) * 9.0, unit()],
                    0.05 + 0.6 * unit(),
                    unit() < 0.5,
                ));
            }
            jobs.push((camera, meshes, dots, fine));
        }
        jobs
    }

    fn tile_list_draws<'a>(
        meshes: &'a [SurfaceMesh],
        dots: &[([f64; 3], f64, bool)],
        case: usize,
    ) -> Vec<ThreeDDraw<'a>> {
        let white = Srgb::from_rgb8(255, 255, 255).to_linear(0.9);
        let mut draws = Vec::new();
        for (index, mesh) in meshes.iter().enumerate() {
            let mut draw = SurfaceDraw::new(mesh);
            draw.depth_test = (index + case).is_multiple_of(3);
            draws.push(ThreeDDraw::Surface(draw));
        }
        for &(center, radius, glow) in dots {
            draws.push(ThreeDDraw::TrueDot(if glow {
                TrueDotDraw::glow(center, radius, white)
            } else {
                TrueDotDraw::new(center, radius, white)
            }));
        }
        draws
    }

    /// `count` dots over and past the frame, from a fixed generator: some
    /// across its edges (so clipped), some wholly outside it, some behind the
    /// camera, some of zero radius.
    fn cloud_test_dots(camera: &Camera, count: usize, seed: u64) -> Vec<CloudDot> {
        let mut state = seed | 1;
        let mut unit = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        let eye = camera.location();
        (0..count)
            .map(|index| {
                let (center, radius) = match index % 11 {
                    0 => ([eye[0], eye[1] + unit() - 0.5, eye[2] + 4.0], 0.5),
                    1 => ([unit() * 4.0, unit() * 2.0, 0.0], 0.0),
                    _ => (
                        [
                            (unit() - 0.5) * 18.0,
                            (unit() - 0.5) * 11.0,
                            unit() * 2.0 - 1.0,
                        ],
                        0.02 + 0.7 * unit(),
                    ),
                };
                CloudDot {
                    center,
                    radius,
                    color: Srgb::from_rgb8(
                        (unit() * 255.0) as u8,
                        (unit() * 255.0) as u8,
                        (unit() * 255.0) as u8,
                    )
                    .to_linear(0.3 + 0.7 * unit()),
                }
            })
            .collect()
    }

    /// `draws` with each cloud replaced by its true dots, built field by
    /// field (not through [`DotCloudDraw::true_dot`]).
    fn clouds_as_true_dots<'a>(draws: &[ThreeDDraw<'a>]) -> Vec<ThreeDDraw<'a>> {
        let mut out = Vec::new();
        for &draw in draws {
            let ThreeDDraw::DotCloud(cloud) = draw else {
                out.push(draw);
                continue;
            };
            out.extend(cloud.dots.iter().map(|dot| {
                ThreeDDraw::TrueDot(TrueDotDraw {
                    glow_factor: cloud.glow_factor,
                    anti_alias_width: cloud.anti_alias_width,
                    shading: cloud.shading,
                    depth_test: cloud.depth_test,
                    ..TrueDotDraw::new(dot.center, dot.radius, dot.color)
                })
            }));
        }
        out
    }

    /// The first scalar at which two tables differ, if any.
    fn first_difference<T: PartialEq>(a: &[T], b: &[T]) -> Option<usize> {
        (a.len() != b.len())
            .then_some(a.len().min(b.len()))
            .or_else(|| a.iter().zip(b).position(|(a, b)| a != b))
    }

    /// What the kernel reads of a frame in each tile, in its order: every
    /// listed triangle of every command, with its command's shader, depth
    /// test and texture row. With the frame's rows, slabs, triangle slabs,
    /// texture rows and parameters it is all the kernel reads.
    fn kernel_visits(flat: &FlatThreeDFrame<'_>) -> Vec<Vec<[u32; 4]>> {
        let ranges = flat.draw_u32.as_chunks::<THREE_D_DRAW_U32_STRIDE>().0;
        flat.tile_offsets
            .windows(2)
            .map(|tile| {
                (tile[0] as usize..tile[1] as usize)
                    .flat_map(|command| {
                        let draw = ranges[flat.tile_draws[command] as usize];
                        let listed = flat.command_triangles[command] as usize
                            ..flat.command_triangles[command + 1] as usize;
                        flat.tile_triangles[listed]
                            .iter()
                            .map(move |&triangle| [triangle, draw[2], draw[3], draw[4]])
                    })
                    .collect()
            })
            .collect()
    }

    /// Two frames the kernel draws alike, tile for tile: the same parameters
    /// but the draw count, the same rows, slabs, triangle slabs, texture rows
    /// and texels (f32 by bits), and the same visits in every tile
    /// ([`kernel_visits`]).
    fn assert_same_kernel_frames(a: &FlatThreeDFrame<'_>, b: &FlatThreeDFrame<'_>, label: &str) {
        let bits = |values: &[f32]| {
            values
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>()
        };
        for (name, left, right) in [
            ("params_u32", &a.params_u32[..5], &b.params_u32[..5]),
            ("triangle_slabs", &a.triangle_slabs, &b.triangle_slabs),
            ("texture_u32", &a.texture_u32, &b.texture_u32),
        ] {
            assert_eq!(first_difference(left, right), None, "{label}: {name}");
        }
        for (name, left, right) in [
            ("params_f32", &a.params_f32, &b.params_f32),
            ("triangles", &a.triangles, &b.triangles),
            ("draw_f32", &a.draw_f32, &b.draw_f32),
        ] {
            assert_eq!(
                first_difference(&bits(left), &bits(right)),
                None,
                "{label}: {name}"
            );
        }
        let (ours, theirs) = (kernel_visits(a), kernel_visits(b));
        assert_eq!(ours.len(), theirs.len(), "{label}: tiles");
        for (tile, (ours, theirs)) in ours.iter().zip(&theirs).enumerate() {
            assert_eq!(first_difference(ours, theirs), None, "{label}: tile {tile}");
        }
        assert_eq!(a.texel_count, b.texel_count, "{label}: texels");
        assert_eq!(a.bloom, b.bloom, "{label}: bloom");
    }

    /// A cloud test's camera, backdrop, plain and lit dots, and fine tile.
    type CloudFrame = (Camera, SurfaceMesh, Vec<CloudDot>, Vec<CloudDot>, u32);

    /// Cameras and the draws of a cloud test: a backdrop, a plain cloud large
    /// enough for several host workers, a true dot, an empty cloud, and a lit,
    /// depth-tested glow cloud.
    fn cloud_frames() -> Vec<CloudFrame> {
        [
            ((96_u32, 72_u32), 1_u8, 8_u32),
            ((80, 64), 2, 8),
            ((64, 48), 4, 16),
        ]
        .into_iter()
        .enumerate()
        .map(|(case, (resolution, samples, fine))| {
            let camera = Camera::new(CameraConfig {
                resolution,
                samples,
                background: Srgb::from_rgb8(4, 8, 16).to_linear(1.0),
                ..CameraConfig::default()
            })
            .expect("camera");
            let color = Srgb::from_rgb8(40, 60, 90).to_linear(1.0);
            let normal = [0.0, 0.0, 1.0];
            let backdrop = SurfaceMesh::new(
                vec![
                    SurfaceVertex::colored([-9.0, -6.0, -1.5], normal, color),
                    SurfaceVertex::colored([9.0, -6.0, -1.5], normal, color),
                    SurfaceVertex::colored([0.0, 7.0, -1.5], normal, color),
                ],
                vec![0, 1, 2],
            )
            .expect("backdrop");
            let seed = 0x9E37_79B9_7F4A_7C15_u64.wrapping_mul(case as u64 + 1);
            // Several runs of dots, flattened by several workers.
            let plain = cloud_test_dots(&camera, 4 * TRIANGLES_PER_FLATTEN_WORKER + 77, seed);
            let lit = cloud_test_dots(&camera, 900, seed ^ 0xABCD);
            (camera, backdrop, plain, lit, fine)
        })
        .collect()
    }

    fn cloud_draws<'a>(
        backdrop: &'a SurfaceMesh,
        plain: &'a [CloudDot],
        lit: &'a [CloudDot],
    ) -> [ThreeDDraw<'a>; 5] {
        [
            ThreeDDraw::Surface(SurfaceDraw::new(backdrop)),
            ThreeDDraw::DotCloud(DotCloudDraw::new(plain)),
            ThreeDDraw::TrueDot(TrueDotDraw::glow(
                [0.5, 0.2, 0.3],
                1.2,
                Srgb::from_rgb8(255, 170, 0).to_linear(0.8),
            )),
            ThreeDDraw::DotCloud(DotCloudDraw::new(&[])),
            ThreeDDraw::DotCloud(DotCloudDraw {
                shading: [0.4, 0.3, 0.2],
                depth_test: true,
                anti_alias_width: 1.25,
                ..DotCloudDraw::glow(lit)
            }),
        ]
    }

    #[test]
    fn a_dot_clouds_frame_is_its_true_dots_frame_to_the_kernel() {
        // FrankenLife FL-033, FL-034: the derive compiles a cloud's dots
        // into the slabs and rows of their true dots and draws the cloud as
        // one draw of them. The frame's rows, slabs and triangle slabs are
        // the true dots' frame's, scalar for scalar, and in every tile the
        // kernel visits the same triangles in the same order with the same
        // shader, depth test and texture row, on any number of threads.
        for (case, (camera, backdrop, plain, lit, fine)) in cloud_frames().iter().enumerate() {
            let draws = cloud_draws(backdrop, plain, lit);
            let true_dots = clouds_as_true_dots(&draws);
            let tiling = crate::bin::Tiling {
                macro_tile: 32,
                fine_tile: *fine,
            };
            let oracle = ThreeDJob::new(camera, &true_dots, tiling).expect("true dots");
            let expected = FlatThreeDFrame::derive_on(&oracle, TriangleBins::PerTile, 1)
                .expect("true dots' frame");
            // The frame holds clipped dots, empty dots and plain pairs.
            let counts = expected
                .draw_u32
                .as_chunks::<THREE_D_DRAW_U32_STRIDE>()
                .0
                .iter()
                .filter(|draw| draw[2] == THREE_D_SHADER_DOT)
                .map(|draw| draw[1])
                .collect::<Vec<_>>();
            assert!(counts.contains(&0) && counts.contains(&2), "case {case}");
            assert!(
                counts.iter().any(|&count| count > 2),
                "case {case}: no clipped dot"
            );
            // Workers split the cloud's dots into runs and its rows between
            // them, so a flatten worker starts inside a run.
            assert!(plain.len() >= 3 * DOTS_PER_CLOUD_WORKER, "case {case}");
            let rows = expected.triangles.len() / THREE_D_TRIANGLE_STRIDE;
            assert!(
                rows >= 3 * TRIANGLES_PER_FLATTEN_WORKER,
                "case {case}: {rows} rows"
            );
            let job = ThreeDJob::new(camera, &draws, tiling).expect("cloud job");
            for threads in [1, 2, 8] {
                let flat = FlatThreeDFrame::derive_on(&job, TriangleBins::PerTile, threads)
                    .expect("cloud frame");
                assert_same_kernel_frames(&flat, &expected, &format!("case {case}, {threads}"));
                // A draw a job draw: each cloud is one.
                assert_eq!(flat.draw_u32.len(), draws.len() * THREE_D_DRAW_U32_STRIDE);
                assert!(
                    flat.tile_draws.len() < expected.tile_draws.len() / 4,
                    "case {case}"
                );
            }
            // The bloom is the job's, as for the true dots.
            let bloom = crate::bloom::Bloom::new(0.3, 2.0).expect("bloom");
            let bloomed = ThreeDJob::new(camera, &draws, tiling)
                .expect("cloud job")
                .with_bloom(bloom.clone());
            assert_eq!(
                FlatThreeDFrame::derive(&bloomed).expect("frame").bloom,
                Some(bloom)
            );
        }
    }

    #[test]
    fn a_dot_clouds_frame_is_refused_when_its_rows_pass_the_job_limits() {
        // The rows a frame makes for a cloud are counted with the job's own
        // against the job's limit, as the job of the true dots counts them.
        let (camera, backdrop, plain, lit, fine) = cloud_frames().swap_remove(0);
        let draws = cloud_draws(&backdrop, &plain, &lit);
        let true_dots = clouds_as_true_dots(&draws);
        let tiling = crate::bin::Tiling {
            macro_tile: 32,
            fine_tile: fine,
        };
        let rows = FlatThreeDFrame::derive(
            &ThreeDJob::new(&camera, &true_dots, tiling).expect("true dots"),
        )
        .expect("frame")
        .triangles
        .len()
            / THREE_D_TRIANGLE_STRIDE;
        for (max_raster_triangles, fits) in [(rows as u64 - 1, false), (rows as u64, true)] {
            let limits = crate::three_d::ThreeDPreparationLimits {
                max_raster_triangles,
                ..crate::three_d::ThreeDPreparationLimits::default()
            };
            assert_eq!(
                ThreeDJob::new_with_limits(&camera, &true_dots, tiling, limits).is_ok(),
                fits
            );
            let job = ThreeDJob::new_with_limits(&camera, &draws, tiling, limits).expect("job");
            // Fresh, and over a spare of stale rows (FL-034).
            let stale = vec![f32::from_bits(0x7FC0_BEEF); rows * THREE_D_TRIANGLE_STRIDE];
            for spare in [Vec::new(), stale] {
                match FlatThreeDFrame::derive_over(&job, TriangleBins::PerTile, 4, spare) {
                    Ok(flat) => {
                        assert!(fits);
                        assert_eq!(flat.triangles.len(), rows * THREE_D_TRIANGLE_STRIDE);
                    }
                    Err(error) => {
                        assert!(!fits);
                        assert!(
                            matches!(error, MetalError::Frame(FrameError::TooLarge)),
                            "{error:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn pulled_tasks_come_back_in_task_order_each_done_once() {
        for tasks in [0, 1, 2, 7, 64, 300] {
            for workers in [0, 1, 2, 3, 8, 64] {
                for refused in [0_u64, 0b10, 0b1010_1010, u64::MAX] {
                    let calls = std::sync::atomic::AtomicUsize::new(0);
                    HOST_WORKERS_REFUSED.set(refused);
                    HOST_RUNS_OFFERED.set(0);
                    let done = on_host_workers_pulling(tasks, workers, |task| {
                        calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        task * 3 + 1
                    });
                    let offered = HOST_RUNS_OFFERED.get();
                    HOST_WORKERS_REFUSED.set(0);
                    let label = format!("{tasks} tasks, {workers} workers, refused {refused:#b}");
                    assert_eq!(
                        done,
                        (0..tasks).map(|task| task * 3 + 1).collect::<Vec<_>>(),
                        "{label}"
                    );
                    assert_eq!(calls.into_inner(), tasks, "{label}");
                    let pullers = workers.min(tasks);
                    assert_eq!(
                        offered,
                        if pullers < 2 { 0 } else { pullers - 1 },
                        "{label}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_held_task_leaves_the_rest_to_the_other_pullers() {
        // Task 0 waits until every other task is done: with shares fixed in
        // advance its thread would hold the tasks after it, and it would
        // wait out its whole limit.
        let tasks = 16;
        let others = std::sync::atomic::AtomicUsize::new(0);
        let done = on_host_workers_pulling(tasks, 4, |task| {
            if task > 0 {
                others.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return true;
            }
            let start = Instant::now();
            while others.load(std::sync::atomic::Ordering::SeqCst) < tasks - 1 {
                if start.elapsed() > Duration::from_secs(60) {
                    return false;
                }
                std::thread::yield_now();
            }
            true
        });
        assert_eq!(done, vec![true; tasks]);
    }

    #[test]
    fn every_clouds_runs_compile_in_one_phase_as_the_cloud_alone_would() {
        // A cloud's runs (its dots' slabs, counts, bounds and rows) are those
        // of a job holding that cloud alone, so its own preparation limits
        // are met run for run as before; and every cloud's runs are offered
        // to the threads once, not a phase a cloud.
        fn surface(mesh: &SurfaceMesh) -> ThreeDDraw<'_> {
            ThreeDDraw::Surface(SurfaceDraw::new(mesh))
        }
        fn cloud(dots: &[CloudDot]) -> ThreeDDraw<'_> {
            ThreeDDraw::DotCloud(DotCloudDraw::new(dots))
        }
        // A run's slabs, counts, bounds and rows as bits, and its flag.
        type RunBits = (Vec<u32>, Vec<u32>, Vec<Option<[u64; 4]>>, Vec<u32>, bool);
        fn run_bits(run: &CloudRun) -> RunBits {
            (
                run.slabs
                    .as_flattened()
                    .iter()
                    .map(|value| value.to_bits())
                    .collect(),
                run.counts.clone(),
                run.bounds
                    .iter()
                    .map(|bounds| bounds.map(|bounds| bounds.map(f64::to_bits)))
                    .collect(),
                run.rows
                    .as_flattened()
                    .iter()
                    .map(|value| value.to_bits())
                    .collect(),
                run.non_finite,
            )
        }
        let (camera, backdrop, plain, lit, fine) = cloud_frames().swap_remove(0);
        let tiling = crate::bin::Tiling {
            macro_tile: 32,
            fine_tile: fine,
        };
        let second = cloud_test_dots(&camera, 3 * DOTS_PER_CLOUD_WORKER + 5, 0x5EED_C10D);
        let draws = [
            surface(&backdrop),
            cloud(&plain),
            cloud(&[]),
            cloud(&lit),
            cloud(&second),
        ];
        let job = ThreeDJob::new(&camera, &draws, tiling).expect("job");
        for threads in [1, 2, 3, 8] {
            HOST_RUNS_OFFERED.set(0);
            let clouds = compile_three_d_clouds(&job, 0, threads).expect("clouds");
            let offered = HOST_RUNS_OFFERED.get();
            assert_eq!(clouds.len(), 4);
            let mut runs = 0;
            for (index, (alone, runs_of)) in
                [cloud(&plain), cloud(&[]), cloud(&lit), cloud(&second)]
                    .into_iter()
                    .zip(&clouds)
                    .enumerate()
            {
                let alone_job = ThreeDJob::new(&camera, &[alone], tiling).expect("alone");
                HOST_RUNS_OFFERED.set(0);
                let expected = compile_three_d_clouds(&alone_job, 0, threads).expect("alone");
                assert_eq!(expected.len(), 1);
                assert_eq!(
                    runs_of.iter().map(run_bits).collect::<Vec<_>>(),
                    expected[0].iter().map(run_bits).collect::<Vec<_>>(),
                    "cloud {index}, {threads} threads"
                );
                runs += runs_of.len();
            }
            let pullers = threads.min(runs);
            assert_eq!(
                offered,
                if pullers < 2 { 0 } else { pullers - 1 },
                "{threads} threads, {runs} runs"
            );
            if threads == 8 {
                // Two clouds of several runs each: one phase for both.
                assert!(clouds[0].len() > 1 && clouds[3].len() > 1, "{threads}");
                assert_eq!(offered, 7);
            }
        }
    }

    #[test]
    fn scalars_are_finite_exactly_when_every_one_is() {
        let specials = [
            0.0,
            -0.0,
            f32::MIN_POSITIVE,
            f32::from_bits(1),
            -f32::from_bits(0x007f_ffff),
            f32::MAX,
            f32::MIN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
            -f32::NAN,
            f32::from_bits(0x7f80_0001),
            f32::from_bits(0xffff_ffff),
        ];
        assert!(scalars_finite(&[]));
        for &special in &specials {
            for len in 1..70 {
                for at in 0..len {
                    let mut values = (0..len)
                        .map(|index| index as f32 - 30.5)
                        .collect::<Vec<_>>();
                    values[at] = special;
                    assert_eq!(
                        scalars_finite(&values),
                        special.is_finite(),
                        "{:#x} at {at} of {len}",
                        special.to_bits()
                    );
                }
            }
        }
    }

    #[test]
    fn a_frame_refuses_a_non_finite_scalar_it_writes_on_any_number_of_threads() {
        // A finite f64 past f32's range is infinite in the frame's f32
        // tables: in a cloud dot's draw and rows (its colour), or only in a
        // surface's rows (its uv, which no draw scalar holds), the first or
        // the last of them. The frame refuses each with the one thread's
        // error on any number of threads, also when workers cannot start,
        // and the same frames without it derive.
        let (camera, _, plain, _, fine) = cloud_frames().swap_remove(0);
        let tiling = crate::bin::Tiling {
            macro_tile: 32,
            fine_tile: fine,
        };
        let past = 1.0e39;
        let color = Srgb::from_rgb8(40, 60, 90).to_linear(1.0);
        let normal = [0.0, 0.0, 1.0];
        let backdrop_with = |uv: [f64; 2]| {
            SurfaceMesh::new(
                vec![
                    SurfaceVertex {
                        uv,
                        ..SurfaceVertex::colored([-9.0, -6.0, -1.5], normal, color)
                    },
                    SurfaceVertex::colored([9.0, -6.0, -1.5], normal, color),
                    SurfaceVertex::colored([0.0, 7.0, -1.5], normal, color),
                ],
                vec![0, 1, 2],
            )
            .expect("backdrop")
        };
        let finite = backdrop_with([0.0, 0.0]);
        let far_uv = backdrop_with([past, 0.0]);
        // The first or last dot, moved into the view.
        let colored_past = |at: usize| {
            let mut dots = plain.clone();
            dots[at].center = [0.5, -0.25, 0.0];
            dots[at].radius = 0.3;
            dots[at].color.r = past;
            dots
        };
        let (first_dot, last_dot) = (colored_past(0), colored_past(plain.len() - 1));
        fn surface(mesh: &SurfaceMesh) -> ThreeDDraw<'_> {
            ThreeDDraw::Surface(SurfaceDraw::new(mesh))
        }
        fn cloud(dots: &[CloudDot]) -> ThreeDDraw<'_> {
            ThreeDDraw::DotCloud(DotCloudDraw::new(dots))
        }
        // A dot's shading is in its draw's scalars and not in its rows.
        let shaded_past = [past, 0.0, 0.0];
        let shaded_dot = ThreeDDraw::TrueDot(TrueDotDraw {
            shading: shaded_past,
            ..TrueDotDraw::new([0.5, -0.25, 0.0], 0.3, color)
        });
        let shaded_cloud = ThreeDDraw::DotCloud(DotCloudDraw {
            shading: shaded_past,
            ..DotCloudDraw::new(&plain)
        });
        // Each case: its draws, whether their rows are finite, whether the
        // frame derives.
        let cases = [
            (
                "finite, surface first",
                vec![surface(&finite), cloud(&plain)],
                true,
                true,
            ),
            (
                "finite, surface last",
                vec![cloud(&plain), surface(&finite)],
                true,
                true,
            ),
            (
                "uv, surface first",
                vec![surface(&far_uv), cloud(&plain)],
                false,
                false,
            ),
            (
                "uv, surface last",
                vec![cloud(&plain), surface(&far_uv)],
                false,
                false,
            ),
            (
                "colour, first dot",
                vec![surface(&finite), cloud(&first_dot)],
                false,
                false,
            ),
            (
                "colour, last dot",
                vec![surface(&finite), cloud(&last_dot)],
                false,
                false,
            ),
            (
                "shading, a true dot",
                vec![surface(&finite), cloud(&plain), shaded_dot],
                true,
                false,
            ),
            (
                "shading, the cloud",
                vec![surface(&finite), shaded_cloud],
                true,
                false,
            ),
        ];
        let refused = format!(
            "{:?}",
            Err::<(), _>(MetalError::Layout(
                "3D f32 packet contains a non-finite value"
            ))
        );
        for (label, draws, rows_finite, finite) in &cases {
            // The value reaches the rows of the frame's true dots, or not.
            let true_dots = clouds_as_true_dots(draws);
            let oracle = ThreeDJob::new(&camera, &true_dots, tiling).expect("true dots");
            let rows = sequential_triangle_rows(&oracle);
            assert!(
                rows.len() >= 3 * TRIANGLES_PER_FLATTEN_WORKER * THREE_D_TRIANGLE_STRIDE,
                "{label}"
            );
            assert_eq!(
                rows.iter().all(|value| value.is_finite()),
                *rows_finite,
                "{label}"
            );
            let job = ThreeDJob::new(&camera, draws, tiling).expect("job");
            for (threads, workers_refused) in [
                (1, 0),
                (2, 0),
                (3, 0),
                (8, 0),
                (8, u64::MAX),
                (8, 0b1010_1010),
            ] {
                HOST_WORKERS_REFUSED.set(workers_refused);
                let derived = FlatThreeDFrame::derive_on(&job, TriangleBins::PerTile, threads)
                    .map(|flat| flat.triangles.len());
                HOST_WORKERS_REFUSED.set(0);
                let label = format!("{label}: {threads} threads, refused {workers_refused:#b}");
                if *finite {
                    assert!(derived.is_ok(), "{label}: {derived:?}");
                } else {
                    assert_eq!(format!("{:?}", derived.map(|_| ())), refused, "{label}");
                }
            }
        }
    }

    /// `count` draw bounds over and past a `width` x `height` frame of `tile`
    /// pixel tiles, from a fixed generator: some none, some lying on tile
    /// lines, some spanning the frame, some wholly outside it, most small and
    /// some across its edges.
    fn bin_test_bounds(count: usize, width: u32, height: u32, tile: u32) -> Vec<Option<[f64; 4]>> {
        let mut state = 0x5851_F42D_4C95_7F2D_u64;
        let mut unit = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        let (w, h, t) = (f64::from(width), f64::from(height), f64::from(tile));
        (0..count)
            .map(|index| match index % 9 {
                0 => None,
                1 => {
                    let x = t * (unit() * (w / t)).floor();
                    let y = t * (unit() * (h / t)).floor();
                    Some([x, y, x + t, y])
                }
                2 => Some([-w, -h, 2.0 * w, 2.0 * h]),
                3 => Some([w + 1.0 + unit() * w, 0.0, 3.0 * w, h]),
                _ => {
                    let (x, y) = (unit() * (w + 20.0) - 10.0, unit() * (h + 20.0) - 10.0);
                    let r = unit() * 6.0;
                    Some([x - r, y - r, x + r, y + r])
                }
            })
            .collect()
    }

    #[test]
    fn a_frames_bins_are_one_threads_on_any_number_with_each_tiles_draws_in_order() {
        // FrankenLife FL-033: a frame of a 100,000-organism view holds about
        // 200,000 draws, and they are binned in runs on the host workers. The
        // bins are the one thread's, and each tile lists exactly the draws
        // whose bounds meet it, edges included, in draw order: an oracle over
        // every tile and draw.
        let (width, height, tile) = (100_u32, 70_u32, 8_u32);
        let bounds = bin_test_bounds(3 * DRAWS_PER_BIN_WORKER + 333, width, height, tile);
        let mut offsets = vec![0_u32];
        let mut listed = Vec::new();
        for y in 0..height.div_ceil(tile) {
            for x in 0..width.div_ceil(tile) {
                let [x0, y0] = [x * tile, y * tile];
                let [x1, y1] = [(x0 + tile).min(width), (y0 + tile).min(height)];
                let [x0, y0, x1, y1] = [x0, y0, x1, y1].map(f64::from);
                for (draw, bounds) in bounds.iter().enumerate() {
                    if let Some([left, top, right, bottom]) = *bounds
                        && right >= x0
                        && bottom >= y0
                        && left <= x1
                        && top <= y1
                    {
                        listed.push(u32::try_from(draw).expect("draw index"));
                    }
                }
                offsets.push(u32::try_from(listed.len()).expect("offset"));
            }
        }
        let oracle = (offsets, listed);
        // Spanning draws are in every tile; small ones in a few.
        assert!(
            oracle.1.len() > 2 * bounds.len(),
            "{} listed",
            oracle.1.len()
        );
        for threads in [1, 2, 3, 8, 64] {
            assert_eq!(
                stable_three_d_bins(&bounds, width, height, tile, threads).expect("bins"),
                oracle,
                "{threads} threads"
            );
        }
        // A non-finite bound is refused on any number of threads; here it is
        // in the last run.
        let mut refused = bounds;
        refused[3 * DRAWS_PER_BIN_WORKER + 100] = Some([0.0, f64::NAN, 4.0, 4.0]);
        for threads in [1, 2, 8] {
            assert!(
                matches!(
                    stable_three_d_bins(&refused, width, height, tile, threads),
                    Err(MetalError::Layout("non-finite 3D draw bounds"))
                ),
                "{threads} threads"
            );
        }
    }

    #[test]
    fn a_draws_bin_rectangle_is_the_tiles_it_is_binned_to() {
        // FL-034: a cloud's dot keeps its triangles to the tiles its true
        // dot's draw is binned to, as `three_d_bin_rectangle` gives them:
        // exactly the tiles `visit_three_d_tiles` visits, for bounds inside,
        // across and outside the frame, on and a hair off tile edges, points
        // and spans, at several frame and tile sizes.
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut unit = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        let mut met = 0_usize;
        for [width, height, tile] in [[64_u32, 48, 8], [100, 37, 16], [33, 70, 4], [8, 8, 16]] {
            let edge = |unit: f64, extent: u32| {
                let at = (unit * f64::from(extent / tile + 2)).floor() * f64::from(tile);
                [at, at - 1e-9, at + 1e-9, at - 0.5, f64::from(extent)][(unit * 5e3) as usize % 5]
            };
            for case in 0..4000 {
                let (x, y) = (
                    unit() * f64::from(width + 2 * tile) - f64::from(tile),
                    unit() * f64::from(height + 2 * tile) - f64::from(tile),
                );
                let bounds = match case % 4 {
                    0 => [x, y, x, y],
                    1 => [x, y, x + unit() * 3.0 * f64::from(tile), y + unit() * 20.0],
                    2 => {
                        let (x, y) = (edge(unit(), width), edge(unit(), height));
                        [
                            x,
                            y,
                            edge(unit(), width).max(x),
                            edge(unit(), height).max(y),
                        ]
                    }
                    _ => [x - 1e3, y, x + 1e3, y + unit()],
                };
                let mut visited = Vec::new();
                visit_three_d_tiles(Some(bounds), width, height, tile, |index| {
                    visited.push(index);
                    Ok(())
                })
                .expect("finite bounds");
                let cols = width.div_ceil(tile) as usize;
                let rectangle = three_d_bin_rectangle(bounds, width, height, tile).map_or(
                    Vec::new(),
                    |[col_lo, col_hi, row_lo, row_hi]| {
                        (row_lo as usize..=row_hi as usize)
                            .flat_map(|row| {
                                (col_lo as usize..=col_hi as usize).map(move |col| row * cols + col)
                            })
                            .collect()
                    },
                );
                assert_eq!(rectangle, visited, "{width}x{height}/{tile}: {bounds:?}");
                met += usize::from(!visited.is_empty());
            }
        }
        assert!(met > 8000, "{met} bounds met tiles");
    }

    #[test]
    fn a_clouds_triangle_keeps_to_its_dots_tiles() {
        // Within its dot's tiles: the overlap of the two rectangles, none
        // when they miss, and none for a dot binned nowhere, whose true
        // dot's draw no band lists (so not even a refused corner refuses).
        let meets = TriangleTiles::Meets([1, 4, 2, 6]);
        assert_eq!(
            three_d_tiles_within(meets, Some([3, 9, 0, 3])),
            TriangleTiles::Meets([3, 4, 2, 3])
        );
        assert_eq!(
            three_d_tiles_within(meets, Some([1, 4, 2, 6])),
            meets,
            "its own tiles"
        );
        assert_eq!(
            three_d_tiles_within(meets, Some([5, 9, 0, 9])),
            TriangleTiles::None
        );
        assert_eq!(
            three_d_tiles_within(meets, Some([0, 9, 7, 9])),
            TriangleTiles::None
        );
        assert_eq!(three_d_tiles_within(meets, None), TriangleTiles::None);
        assert_eq!(
            three_d_tiles_within(TriangleTiles::Refused, Some([0, 0, 0, 0])),
            TriangleTiles::Refused
        );
        assert_eq!(
            three_d_tiles_within(TriangleTiles::Refused, None),
            TriangleTiles::None
        );
        assert_eq!(
            three_d_tiles_within(TriangleTiles::None, Some([0, 9, 0, 9])),
            TriangleTiles::None
        );
        // A triangle's dot, by its slab: slabs 1 to 3 are a run's dots (the
        // second binned nowhere), slab 0 and 4 are draws' own.
        let bounds = [
            Some([0.0, 0.0, 3.0, 3.0]),
            None,
            Some([20.0, 9.0, 30.0, 12.0]),
        ];
        let runs = [(1_usize, bounds.as_slice())];
        let within = DotTiles {
            triangle_slabs: &[0, 1, 1, 2, 3, 3, 4],
            runs: &runs,
        };
        let dims = [64, 48, 8];
        let of = (0..8)
            .map(|triangle| within.of(triangle, dims))
            .collect::<Vec<_>>();
        assert_eq!(
            of,
            [
                Err(()),
                Ok(Some([0, 0, 0, 0])),
                Ok(Some([0, 0, 0, 0])),
                Ok(None),
                Ok(Some([2, 3, 1, 1])),
                Ok(Some([2, 3, 1, 1])),
                Err(()),
                Err(()),
            ]
        );
    }

    #[test]
    fn a_frames_tile_commands_are_refused_alike_on_any_number_of_threads() {
        // FrankenLife FL-033: `validate` checks the tile commands in runs on
        // the host workers. A frame's tables pass on any number; a fault is
        // refused with one thread's error wherever it lies, and of two faults
        // in different runs, a command naming no draw is refused before
        // descending triangle offsets, and those before a triangle outside
        // its draw, as one thread checks them.
        // A frame of true dots: thousands of commands (a cloud is one draw).
        let (camera, backdrop, plain, lit, fine) = cloud_frames().swap_remove(0);
        let draws = clouds_as_true_dots(&cloud_draws(&backdrop, &plain, &lit));
        let tiling = crate::bin::Tiling {
            macro_tile: 32,
            fine_tile: fine,
        };
        let job = ThreeDJob::new(&camera, &draws, tiling).expect("job");
        let frame = FlatThreeDFrame::derive_on(&job, TriangleBins::PerTile, 8).expect("frame");
        let commands = frame.tile_draws.len();
        assert!(
            commands >= 2 * COMMANDS_PER_CHECK_WORKER,
            "{commands} commands"
        );
        let refusals = |flat: &mut FlatThreeDFrame<'_>| {
            [1, 2, 8].map(|threads| {
                flat.threads = threads;
                match flat.validate() {
                    Ok(()) => None,
                    Err(MetalError::Layout(message)) => Some(message),
                    Err(error) => panic!("{error:?}"),
                }
            })
        };
        let mut flat = FlatThreeDFrame::derive_on(&job, TriangleBins::PerTile, 8).expect("frame");
        assert_eq!(refusals(&mut flat), [None; 3]);

        // Faults early (the first run) and late (the last).
        let no_draw = |flat: &mut FlatThreeDFrame<'_>, command: usize| {
            flat.tile_draws[command] = u32::try_from(flat.draw_u32.len()).expect("draws");
        };
        let descend = |flat: &mut FlatThreeDFrame<'_>, command: usize| {
            flat.command_triangles[command] = flat.command_triangles[command + 1] + 1;
        };
        let listed = (0..commands)
            .filter(|&command| {
                frame.command_triangles[command] < frame.command_triangles[command + 1]
            })
            .collect::<Vec<_>>();
        let outside = |flat: &mut FlatThreeDFrame<'_>, command: usize| {
            let entry = flat.command_triangles[command] as usize;
            flat.tile_triangles[entry] = u32::MAX;
        };
        // An offset past the lists: where it ends a run, that run's offsets
        // ascend and its last list would pass the lists' end.
        let past = |flat: &mut FlatThreeDFrame<'_>, command: usize| {
            flat.command_triangles[command] =
                u32::try_from(flat.tile_triangles.len() + 5).expect("entries");
        };
        let (early, late) = (listed[3], listed[listed.len() - 3]);
        let tile_csr = Some("3D stable tile CSR");
        let triangle_csr = Some("3D tile triangle CSR");
        let outside_draw = Some("3D tile triangle outside its draw");
        // A case: its label, its faults and the commands they are planted
        // at, and the refusal expected.
        type Fault<'f> = &'f dyn Fn(&mut FlatThreeDFrame<'_>, usize);
        type Case<'f> = (&'static str, Vec<(Fault<'f>, usize)>, Option<&'static str>);
        let cases: [Case<'_>; 7] = [
            ("no draw, late", vec![(&no_draw, late)], tile_csr),
            ("descending, late", vec![(&descend, late)], triangle_csr),
            ("outside, early", vec![(&outside, early)], outside_draw),
            ("outside, late", vec![(&outside, late)], outside_draw),
            (
                "descending early, no draw late",
                vec![(&descend, early), (&no_draw, late)],
                tile_csr,
            ),
            (
                "outside early, descending late",
                vec![(&outside, early), (&descend, late)],
                triangle_csr,
            ),
            // At the end of the first of two runs.
            (
                "past the lists",
                vec![(&past, commands.div_ceil(2))],
                triangle_csr,
            ),
        ];
        for (label, faults, refusal) in cases {
            let mut flat =
                FlatThreeDFrame::derive_on(&job, TriangleBins::PerTile, 8).expect("frame");
            for (fault, command) in faults {
                fault(&mut flat, command);
            }
            assert_eq!(refusals(&mut flat), [refusal; 3], "{label}");
        }
    }

    /// Diagnostic, not a gate: host preparation of 200,000 dots at 1080p
    /// (FrankenLife's 100k organisms, a dot and a halo each), as true dots
    /// and as one cloud, from the draws to the frame's tables, alternating.
    /// `cargo test --release --features metal -p fmn-render --lib
    /// dot_cloud_preparation_timing -- --ignored --nocapture`
    #[test]
    #[ignore = "timing diagnostic"]
    fn dot_cloud_preparation_timing() {
        let camera = Camera::new(CameraConfig {
            resolution: (1920, 1080),
            samples: 2,
            ..CameraConfig::default()
        })
        .expect("camera");
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut unit = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        let dots = (0..200_000)
            .map(|_| CloudDot {
                center: [(unit() - 0.5) * 14.0, (unit() - 0.5) * 7.8, 0.0],
                radius: 0.01 + 0.03 * unit(),
                color: Srgb::from_rgb8(200, 220, 255).to_linear(0.4 + 0.6 * unit()),
            })
            .collect::<Vec<_>>();
        let draws = [ThreeDDraw::DotCloud(DotCloudDraw::glow(&dots))];
        let true_dots = clouds_as_true_dots(&draws);
        let tiling = crate::bin::Tiling::default();
        let limits = crate::three_d::ThreeDPreparationLimits::default();
        for threads in [1, 8] {
            let mut times = [Vec::new(), Vec::new()];
            for round in 0..12 {
                for side in [round % 2, 1 - round % 2] {
                    let draws: &[ThreeDDraw<'_>] = if side == 0 { &true_dots } else { &draws };
                    let start = Instant::now();
                    let job = ThreeDJob::new_with_threads(&camera, draws, tiling, limits, threads)
                        .expect("job");
                    let built = start.elapsed();
                    let flat = FlatThreeDFrame::derive(&job).expect("frame");
                    let total = start.elapsed();
                    std::hint::black_box(&flat);
                    if round >= 2 {
                        times[side].push((built.as_secs_f64(), total.as_secs_f64()));
                    }
                }
            }
            for (side, label) in [(0, "true dots"), (1, "cloud")] {
                let mut built = times[side].iter().map(|time| time.0).collect::<Vec<_>>();
                let mut total = times[side].iter().map(|time| time.1).collect::<Vec<_>>();
                built.sort_by(f64::total_cmp);
                total.sort_by(f64::total_cmp);
                let mean = total.iter().sum::<f64>() / total.len() as f64;
                let sd = (total.iter().map(|t| (t - mean).powi(2)).sum::<f64>()
                    / (total.len() - 1) as f64)
                    .sqrt();
                println!(
                    "threads {threads} {label}: job p50 {:.2} ms, job+derive p50 {:.2} ms \
                     (min {:.2}, max {:.2}, cv {:.1}%)",
                    built[built.len() / 2] * 1e3,
                    total[total.len() / 2] * 1e3,
                    total[0] * 1e3,
                    total[total.len() - 1] * 1e3,
                    100.0 * sd / mean,
                );
            }
        }
    }

    #[test]
    fn a_three_d_frames_report_times_its_derivation_and_its_kernel_on_the_device() {
        // On the device: a 3D frame's report, raw and RGBA8, carries the
        // host's time deriving its tables and the device's own time for its
        // raster kernel, each within the call's wall time.
        if !MetalRenderer::is_available() {
            return;
        }
        let mut renderer = MetalRenderer::new().expect("Metal renderer");
        let (camera, backdrop, plain, lit, fine) = &cloud_frames()[0];
        let draws = cloud_draws(backdrop, plain, lit);
        let tiling = crate::bin::Tiling {
            macro_tile: 32,
            fine_tile: *fine,
        };
        let job = ThreeDJob::new(camera, &draws, tiling).expect("cloud job");
        let raw = renderer.render_three_d_raw(&job).expect("raw frame").1;
        let rgba8 = renderer.render_three_d_rgba8(&job).expect("RGBA8 frame").1;
        for (label, report) in [("raw", raw), ("RGBA8", rgba8)] {
            let prepare = report.prepare.expect("derivation time");
            let device = report.device_seconds.expect("device time");
            assert!(prepare <= report.elapsed, "{label}: {prepare:?} {report:?}");
            assert!(
                device.is_finite() && device > 0.0 && device <= report.elapsed.as_secs_f64(),
                "{label}: {device} {report:?}"
            );
        }
    }

    #[test]
    fn metal_draws_a_dot_cloud_as_its_true_dots_bytes() {
        // On the device: the raw frame of a cloud job is the true dots' raw
        // frame, byte for byte.
        if !MetalRenderer::is_available() {
            return;
        }
        let mut renderer = MetalRenderer::new().expect("Metal renderer");
        for (case, (camera, backdrop, plain, lit, fine)) in cloud_frames().iter().enumerate() {
            let draws = cloud_draws(backdrop, plain, lit);
            let true_dots = clouds_as_true_dots(&draws);
            let tiling = crate::bin::Tiling {
                macro_tile: 32,
                fine_tile: *fine,
            };
            let job = ThreeDJob::new(camera, &draws, tiling).expect("cloud job");
            let oracle = ThreeDJob::new(camera, &true_dots, tiling).expect("true dots");
            let (cloud, _) = renderer.render_three_d_raw(&job).expect("cloud frame");
            let (expected, _) = renderer
                .render_three_d_raw(&oracle)
                .expect("true dots' frame");
            assert_eq!(
                first_difference(cloud.as_bytes(), expected.as_bytes()),
                None,
                "case {case}"
            );
            // Not an empty frame.
            assert_ne!(
                first_difference(
                    cloud.as_bytes(),
                    renderer
                        .render_three_d_raw(
                            &ThreeDJob::new(camera, &draws[..1], tiling).expect("backdrop")
                        )
                        .expect("backdrop frame")
                        .0
                        .as_bytes()
                ),
                None,
                "case {case}"
            );
        }
    }

    #[test]
    fn a_three_d_frame_reserves_its_triangle_rows_once_at_their_exact_count() {
        // Grown a triangle at a time, the rows would end with slack (the
        // vector doubles); reserved once, they end exactly full. Every
        // tile-list job, whose rows the other tile-list tests check value by
        // value.
        let mut rows = 0_usize;
        for (case, (camera, meshes, dots, fine)) in tile_list_jobs().into_iter().enumerate() {
            let draws = tile_list_draws(&meshes, &dots, case);
            let job = ThreeDJob::new(
                &camera,
                &draws,
                crate::bin::Tiling {
                    macro_tile: 32,
                    fine_tile: fine,
                },
            )
            .expect("job");
            let expected = job
                .prepared_draws()
                .iter()
                .map(|draw| match &draw.primitive {
                    CompiledPrimitive::Triangles { triangles, .. } => triangles.len(),
                    CompiledPrimitive::Vector(_) | CompiledPrimitive::DotCloud { .. } => 0,
                })
                .sum::<usize>()
                * THREE_D_TRIANGLE_STRIDE;
            let flat = FlatThreeDFrame::derive(&job).expect("packet");
            assert_eq!(flat.triangles.len(), expected, "case {case}");
            assert_eq!(flat.triangles.capacity(), expected, "case {case}");
            rows += expected / THREE_D_TRIANGLE_STRIDE;
        }
        assert!(rows > 5_000, "{rows} triangle rows");
    }

    /// Derive `job` over spares of stale rows (a NaN no row holds), as
    /// (rows, room) in scalars: none; shorter than its rows without room
    /// and with it; as long; a little longer; with room for just over twice
    /// as many, and three times as long; on one thread and on eight. Every
    /// table must be the frame derived fresh, bit for bit. A spare with room
    /// for the rows and at most twice them is written over in place; any
    /// other is let go for rows of their exact count. Returns the frame's
    /// triangle scalars.
    fn assert_frames_over_spares(job: &ThreeDJob<'_>, label: &str) -> usize {
        let stale = f32::from_bits(0x7FC0_BEEF);
        let fresh = FlatThreeDFrame::derive_on(job, TriangleBins::PerTile, 1).expect("fresh frame");
        let scalars = fresh.triangles.len();
        let spares = [
            (0, 0),
            (scalars / 3, scalars / 3),
            (scalars / 3, scalars + 3 * THREE_D_TRIANGLE_STRIDE),
            (scalars, scalars),
            (
                scalars + 7 * THREE_D_TRIANGLE_STRIDE,
                scalars + 7 * THREE_D_TRIANGLE_STRIDE,
            ),
            (scalars, 2 * scalars + 1),
            (3 * scalars, 3 * scalars),
        ];
        for (length, room) in spares {
            for threads in [1, 8] {
                let mut spare = Vec::with_capacity(room);
                spare.resize(length, stale);
                assert_eq!(spare.capacity(), room, "{label}");
                let place = spare.as_ptr();
                let flat = FlatThreeDFrame::derive_over(job, TriangleBins::PerTile, threads, spare)
                    .expect("frame over a spare");
                assert!(
                    frame_tables(&flat) == frame_tables(&fresh),
                    "{label}: a spare of {length} in {room}, {threads} threads"
                );
                if (scalars..=2 * scalars + 1).contains(&room) {
                    assert_eq!(
                        flat.triangles.as_ptr(),
                        place,
                        "{label}: {length} in {room}"
                    );
                    assert_eq!(
                        flat.triangles.capacity(),
                        room,
                        "{label}: {length} in {room}"
                    );
                } else {
                    assert_eq!(
                        flat.triangles.capacity(),
                        scalars,
                        "{label}: {length} in {room}"
                    );
                }
            }
        }
        scalars
    }

    #[test]
    fn a_three_d_frame_over_a_spare_is_the_fresh_frame_and_keeps_only_a_spare_that_fits() {
        // FL-034: the renderer keeps a frame's triangle rows for the next,
        // which writes over them rather than allocating and zeroing its own.
        // Cloud frames (clipped, empty and plain dots, several flatten
        // workers) and every tile-list job (surfaces and true dots).
        let mut scalars = 0;
        for (case, (camera, backdrop, plain, lit, fine)) in cloud_frames().iter().enumerate() {
            let draws = cloud_draws(backdrop, plain, lit);
            let tiling = crate::bin::Tiling {
                macro_tile: 32,
                fine_tile: *fine,
            };
            let job = ThreeDJob::new(camera, &draws, tiling).expect("cloud job");
            scalars += assert_frames_over_spares(&job, &format!("cloud case {case}"));
        }
        for (case, (camera, meshes, dots, fine)) in tile_list_jobs().into_iter().enumerate() {
            let draws = tile_list_draws(&meshes, &dots, case);
            let tiling = crate::bin::Tiling {
                macro_tile: 32,
                fine_tile: fine,
            };
            let job = ThreeDJob::new(&camera, &draws, tiling).expect("job");
            scalars += assert_frames_over_spares(&job, &format!("tile-list case {case}"));
        }
        assert!(
            scalars / THREE_D_TRIANGLE_STRIDE > 10_000,
            "{scalars} triangle scalars"
        );
    }

    #[test]
    fn a_renderer_writing_over_its_last_frames_rows_draws_each_frame_as_a_new_renderer() {
        // FL-034: one renderer draws, for each cloud frame, the frame, the
        // frame with a quarter of its plain dots gone, the frame again and
        // its backdrop alone, each raw and then as RGBA8. Its spare rows are
        // written over as long (RGBA8 after raw), longer (fewer dots) and
        // shorter (the frame again, after fewer dots) than the frame's, and
        // let go (after the backdrop, and for it). Every raw and RGBA8 frame
        // is a new renderer's, byte for byte, and the rows it keeps between
        // frames are the last frame's, in at most twice their room.
        if !MetalRenderer::is_available() {
            return;
        }
        let frames = cloud_frames();
        let mut sequence = Vec::new();
        for (camera, backdrop, plain, lit, fine) in &frames {
            let fewer = &plain[..plain.len() * 3 / 4];
            let whole = cloud_draws(backdrop, plain, lit).to_vec();
            sequence.push((camera, whole.clone(), *fine));
            sequence.push((camera, cloud_draws(backdrop, fewer, lit).to_vec(), *fine));
            sequence.push((camera, whole, *fine));
            sequence.push((
                camera,
                vec![ThreeDDraw::Surface(SurfaceDraw::new(backdrop))],
                *fine,
            ));
        }
        let mut renderer = MetalRenderer::new().expect("Metal renderer");
        // Frames written over a spare longer than, as long as and shorter
        // than their rows, and frames whose spare was let go.
        let (mut longer, mut as_long, mut shorter, mut let_go) = (0, 0, 0, 0);
        for (step, (camera, draws, fine)) in sequence.iter().enumerate() {
            let tiling = crate::bin::Tiling {
                macro_tile: 32,
                fine_tile: *fine,
            };
            let job = ThreeDJob::new(camera, draws, tiling).expect("job");
            let scalars = FlatThreeDFrame::derive_on(&job, TriangleBins::PerTile, 1)
                .expect("rows")
                .triangles
                .len();
            let mut frame = |rgba8: bool| {
                let (place, room, rows) = (
                    renderer.spare_triangles.as_ptr(),
                    renderer.spare_triangles.capacity(),
                    renderer.spare_triangles.len(),
                );
                let (bytes, _) = if rgba8 {
                    renderer.render_three_d_rgba8(&job)
                } else {
                    renderer.render_three_d_raw(&job)
                }
                .expect("frame");
                let spare = &renderer.spare_triangles;
                assert_eq!(spare.len(), scalars, "step {step}");
                if (scalars..=2 * scalars + 1).contains(&room) {
                    assert_eq!(
                        (spare.as_ptr(), spare.capacity()),
                        (place, room),
                        "step {step}"
                    );
                    match rows.cmp(&scalars) {
                        std::cmp::Ordering::Greater => longer += 1,
                        std::cmp::Ordering::Equal => as_long += 1,
                        std::cmp::Ordering::Less => shorter += 1,
                    }
                } else {
                    assert_eq!(spare.capacity(), scalars, "step {step}");
                    let_go += 1;
                }
                assert_eq!(
                    renderer.spare_triangle_bytes(),
                    spare.capacity() * size_of::<f32>()
                );
                bytes
            };
            let raw = frame(false);
            let rgba8 = frame(true);
            let mut new = MetalRenderer::new().expect("Metal renderer");
            let (new_raw, _) = new.render_three_d_raw(&job).expect("new raw frame");
            let (new_rgba8, _) = new.render_three_d_rgba8(&job).expect("new rgba8 frame");
            assert_eq!(
                first_difference(raw.as_bytes(), new_raw.as_bytes()),
                None,
                "step {step}"
            );
            assert_eq!(
                first_difference(rgba8.as_bytes(), new_rgba8.as_bytes()),
                None,
                "step {step}"
            );
        }
        let cases = frames.len();
        assert_eq!(
            (longer, shorter, let_go),
            (cases, cases, 2 * cases),
            "{as_long} as long"
        );
        assert_eq!(as_long, 4 * cases);
    }

    #[test]
    fn frames_drawn_through_a_pipeline_are_the_frames_rendered_in_one_call() {
        // FL-034: a ThreeDPipeline draws each frame on a thread of its own
        // while the calling thread prepares the next. Over cloud frames and
        // bloomed frames of their backdrops, each frame's bytes and report
        // are those render_three_d_rgba8 gives the same frames in the same
        // order, also when the drawing thread cannot start (the calling
        // thread draws). While a frame is in flight the pipeline refuses
        // another and lends out no renderer; a refusal of the device work
        // comes back at collection, the renderer back and idle. Dropping a
        // pipeline with a frame in flight waits for the frame.
        if !MetalRenderer::is_available() {
            return;
        }
        let frames = cloud_frames();
        let bloom = Bloom::new(0.4, 2.0).expect("bloom");
        let mut sequence = Vec::new();
        for (camera, backdrop, plain, lit, fine) in &frames {
            sequence.push((
                camera,
                cloud_draws(backdrop, plain, lit).to_vec(),
                *fine,
                false,
            ));
            sequence.push((
                camera,
                vec![ThreeDDraw::Surface(SurfaceDraw::new(backdrop))],
                *fine,
                true,
            ));
        }
        let jobs = sequence
            .iter()
            .map(|(camera, draws, fine, bloomed)| {
                let tiling = crate::bin::Tiling {
                    macro_tile: 32,
                    fine_tile: *fine,
                };
                let job = ThreeDJob::new(camera, draws, tiling).expect("job");
                if *bloomed {
                    job.with_bloom(bloom.clone())
                } else {
                    job
                }
            })
            .collect::<Vec<_>>();
        let mut serial = MetalRenderer::new().expect("Metal renderer");
        let expected = jobs
            .iter()
            .map(|job| serial.render_three_d_rgba8(job).expect("frame"))
            .collect::<Vec<_>>();
        for refused in [false, true] {
            PIPELINE_THREAD_REFUSED.set(refused);
            let mut pipeline = ThreeDPipeline::new(MetalRenderer::new().expect("Metal renderer"));
            assert!(pipeline.collect_rgba8().expect("nothing").is_none());
            let mut prepared = PreparedThreeDFrame::new(&jobs[0], Vec::new()).expect("prepared");
            for (index, (bytes, report)) in expected.iter().enumerate() {
                let label = format!("frame {index}, thread refused {refused}");
                pipeline.submit_rgba8(&prepared).expect("submits");
                assert!(pipeline.in_flight(), "{label}");
                assert!(
                    matches!(
                        pipeline.submit_rgba8(&prepared),
                        Err(MetalError::Pipeline(_))
                    ),
                    "{label}"
                );
                assert!(
                    matches!(pipeline.renderer(), Err(MetalError::Pipeline(_))),
                    "{label}"
                );
                // The next frame, prepared over this one's rows while this
                // one is drawn.
                let rows = prepared.into_rows();
                let next = jobs
                    .get(index + 1)
                    .map(|job| PreparedThreeDFrame::new(job, rows).expect("prepared"));
                let (frame, ours) = pipeline
                    .collect_rgba8()
                    .expect("drawn")
                    .expect("a frame in flight");
                assert!(!pipeline.in_flight(), "{label}");
                assert_eq!(
                    first_difference(frame.as_bytes(), bytes.as_bytes()),
                    None,
                    "{label}"
                );
                assert_eq!(
                    (
                        ours.upload_bytes,
                        ours.readback_bytes,
                        ours.raw_surface_reused,
                        ours.output_surface_reused,
                        ours.threads_per_threadgroup,
                    ),
                    (
                        report.upload_bytes,
                        report.readback_bytes,
                        report.raw_surface_reused,
                        report.output_surface_reused,
                        report.threads_per_threadgroup,
                    ),
                    "{label}"
                );
                assert!(ours.prepare.is_some() && ours.device_seconds.is_some());
                assert!(ours.elapsed >= ours.prepare.unwrap_or_default(), "{label}");
                match next {
                    Some(next) => prepared = next,
                    None => break,
                }
            }
            // A frame whose tiles are too large for the kernel is refused by
            // its device work, as render_three_d_rgba8 refuses it; the
            // pipeline then draws the next frame.
            let (camera, draws, _, _) = &sequence[0];
            let oversized = ThreeDJob::new(
                camera,
                draws,
                crate::bin::Tiling {
                    macro_tile: 64,
                    fine_tile: 64,
                },
            )
            .expect("job");
            let refusal = serial
                .render_three_d_rgba8(&oversized)
                .expect_err("tiles too large");
            assert!(matches!(refusal, MetalError::ThreadgroupTooLarge { .. }));
            let prepared = PreparedThreeDFrame::new(&oversized, Vec::new()).expect("prepared");
            pipeline.submit_rgba8(&prepared).expect("submits");
            let error = pipeline.collect_rgba8().expect_err("refused");
            assert_eq!(error.to_string(), refusal.to_string());
            assert!(!pipeline.in_flight());
            let prepared = PreparedThreeDFrame::new(&jobs[0], Vec::new()).expect("prepared");
            pipeline.submit_rgba8(&prepared).expect("submits");
            let (frame, _) = pipeline.collect_rgba8().expect("drawn").expect("a frame");
            let (again, _) = serial.render_three_d_rgba8(&jobs[0]).expect("frame");
            assert_eq!(first_difference(frame.as_bytes(), again.as_bytes()), None);
            let renderer = pipeline.into_renderer().expect("the renderer");
            assert!(renderer.resident_table_bytes() > 0);
            // A pipeline dropped with a frame in flight joins the drawing
            // thread (or drops the frame its caller drew) and returns.
            let mut dropped = ThreeDPipeline::new(MetalRenderer::new().expect("Metal renderer"));
            dropped.submit_rgba8(&prepared).expect("submits");
            assert!(dropped.in_flight());
            drop(dropped);
        }
        PIPELINE_THREAD_REFUSED.set(false);
    }

    /// The triangle rows as the frame wrote them before threads, verbatim:
    /// each draw's triangles pushed in draw order.
    fn sequential_triangle_rows(job: &ThreeDJob<'_>) -> Vec<f32> {
        fn push_three_d_triangle(out: &mut Vec<f32>, triangle: &crate::three_d::RasterTriangle) {
            for vertex in triangle.vertices {
                out.extend_from_slice(&[
                    vertex.screen[0] as f32,
                    vertex.screen[1] as f32,
                    vertex.inverse_w as f32,
                    vertex.ndc_z as f32,
                    vertex.attributes.world[0] as f32,
                    vertex.attributes.world[1] as f32,
                    vertex.attributes.world[2] as f32,
                    vertex.attributes.normal[0] as f32,
                    vertex.attributes.normal[1] as f32,
                    vertex.attributes.normal[2] as f32,
                    vertex.attributes.color[0] as f32,
                    vertex.attributes.color[1] as f32,
                    vertex.attributes.color[2] as f32,
                    vertex.attributes.color[3] as f32,
                    vertex.attributes.uv[0] as f32,
                    vertex.attributes.uv[1] as f32,
                    vertex.attributes.opacity as f32,
                ]);
            }
        }
        let mut rows = Vec::new();
        for draw in job.prepared_draws() {
            if let CompiledPrimitive::Triangles { triangles, .. } = &draw.primitive {
                for triangle in triangles {
                    push_three_d_triangle(&mut rows, triangle);
                }
            }
        }
        rows
    }

    /// Every table of a frame, as bits.
    fn frame_tables(flat: &FlatThreeDFrame<'_>) -> Vec<Vec<u32>> {
        let bits = |values: &[f32]| values.iter().map(|value| value.to_bits()).collect();
        vec![
            flat.params_u32.clone(),
            bits(&flat.params_f32),
            bits(&flat.triangles),
            flat.draw_u32.clone(),
            bits(&flat.draw_f32),
            flat.tile_offsets.clone(),
            flat.tile_draws.clone(),
            flat.command_triangles.clone(),
            flat.tile_triangles.clone(),
            flat.texture_u32.clone(),
            flat.triangle_slabs.clone(),
            vec![u32::try_from(flat.texel_count).expect("texels")],
        ]
    }

    #[test]
    fn a_frame_flattened_on_threads_is_the_sequential_flatten_bit_for_bit() {
        // A scene of about 50,000 triangle rows: one mesh far larger than a
        // worker's run, then thousands of dots of two rows each (a run
        // boundary can split one), some cut away entirely (empty draws),
        // and loose triangles last. Each worker's rows, every table, and the
        // finiteness refusal anywhere in the rows are those of one thread,
        // also when workers cannot start and the calling thread takes theirs.
        let camera = Camera::new(CameraConfig {
            resolution: (640, 360),
            samples: 2,
            background: Srgb::from_rgb8(4, 8, 16).to_linear(1.0),
            ..CameraConfig::default()
        })
        .expect("camera");
        let mut state = 0x1319_8A2E_0370_7344_u64;
        let mut unit = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        let (nu, nv) = (151_u32, 101_u32);
        let mut vertices = Vec::new();
        for j in 0..nv {
            for i in 0..nu {
                let x = -7.0 + 14.0 * f64::from(i) / f64::from(nu - 1);
                let y = -4.0 + 8.0 * f64::from(j) / f64::from(nv - 1);
                let color = Srgb::from_rgb8(
                    (unit() * 255.0) as u8,
                    (unit() * 255.0) as u8,
                    (unit() * 255.0) as u8,
                )
                .to_linear(0.5 + 0.5 * unit());
                vertices.push(SurfaceVertex::colored(
                    [x, y, 0.3 * (unit() - 0.5)],
                    [0.0, 0.0, 1.0],
                    color,
                ));
            }
        }
        let grid = SurfaceMesh::from_uv_grid(vertices, (nu, nv)).expect("grid");
        let mut loose = Vec::new();
        for _ in 0..300 {
            let center = [(unit() - 0.5) * 16.0, (unit() - 0.5) * 9.0, unit() - 0.5];
            let corner = |unit: &mut dyn FnMut() -> f64| {
                [
                    center[0] + (unit() - 0.5) * 3.0,
                    center[1] + (unit() - 0.5) * 3.0,
                    center[2],
                ]
            };
            let color = Srgb::from_rgb8(200, 120, 40).to_linear(0.5 + 0.5 * unit());
            let normal = [0.0, 0.0, 1.0];
            let vertices = vec![
                SurfaceVertex::colored(corner(&mut unit), normal, color),
                SurfaceVertex::colored(corner(&mut unit), normal, color),
                SurfaceVertex::colored(corner(&mut unit), normal, color),
            ];
            loose.push(SurfaceMesh::new(vertices, vec![0, 1, 2]).expect("triangle"));
        }
        let white = Srgb::from_rgb8(255, 255, 255).to_linear(0.9);
        let mut draws = vec![ThreeDDraw::Surface(SurfaceDraw::new(&grid))];
        for index in 0..10_000 {
            // Every 97th dot sits behind the camera, cut away entirely.
            let z = if index % 97 == 0 { 1.0e3 } else { unit() - 0.5 };
            let center = [(unit() - 0.5) * 15.0, (unit() - 0.5) * 8.5, z];
            let radius = 0.01 + 0.2 * unit();
            draws.push(ThreeDDraw::TrueDot(if index % 2 == 0 {
                TrueDotDraw::glow(center, radius, white)
            } else {
                TrueDotDraw::new(center, radius, white)
            }));
        }
        draws.extend(
            loose
                .iter()
                .map(|mesh| ThreeDDraw::Surface(SurfaceDraw::new(mesh))),
        );
        let tiling = crate::bin::Tiling {
            macro_tile: 32,
            fine_tile: 16,
        };
        let job = ThreeDJob::new(&camera, &draws, tiling).expect("job");
        assert_eq!(job.preparation_threads(), 1);
        let oracle = sequential_triangle_rows(&job);
        let rows = oracle.len() / THREE_D_TRIANGLE_STRIDE;
        let lengths = job
            .prepared_draws()
            .iter()
            .map(|draw| match &draw.primitive {
                CompiledPrimitive::Triangles { triangles, .. } => triangles.len(),
                CompiledPrimitive::Vector(_) | CompiledPrimitive::DotCloud { .. } => 0,
            })
            .collect::<Vec<_>>();
        // Eight workers flatten and eight check; the mesh spans several runs;
        // some draws are empty.
        assert!(rows > 8 * TRIANGLES_PER_FLATTEN_WORKER, "{rows} rows");
        assert!(
            oracle.len() > 8 * SCALARS_PER_CHECK_WORKER,
            "{} scalars",
            oracle.len()
        );
        assert!(lengths[0] > 3 * rows / 8, "mesh {} of {rows}", lengths[0]);
        let empty = lengths.iter().filter(|&&length| length == 0).count();
        assert!(empty >= 50, "{empty} empty draws");

        let one = FlatThreeDFrame::derive(&job).expect("one thread");
        assert_eq!(one.threads, 1);
        let bits = |values: &[f32]| {
            values
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>()
        };
        assert_eq!(bits(&one.triangles), bits(&oracle));
        let tables = frame_tables(&one);
        for threads in [2, 3, 5, 8, 13, 64] {
            for refused in [0_u64, 0b10, 0b1010_1010, u64::MAX] {
                HOST_WORKERS_REFUSED.set(refused);
                let flat = FlatThreeDFrame::derive_on(&job, TriangleBins::PerTile, threads)
                    .expect("threads");
                HOST_WORKERS_REFUSED.set(0);
                assert_eq!(flat.threads, threads);
                assert!(
                    frame_tables(&flat) == tables,
                    "{threads} threads, refused {refused:#b}"
                );
            }
        }
        // A job prepared on threads derives on as many.
        let threaded = ThreeDJob::new_with_threads(
            &camera,
            &draws,
            tiling,
            crate::three_d::ThreeDPreparationLimits::default(),
            8,
        )
        .expect("threaded job");
        assert_eq!(threaded.preparation_threads(), 8);
        let flat = FlatThreeDFrame::derive(&threaded).expect("threaded frame");
        assert_eq!(flat.threads, 8);
        assert!(frame_tables(&flat) == tables);

        // A non-finite scalar anywhere in the rows (each check worker's run,
        // its edges, the first and the last) is refused on any threads, also
        // by the calling thread for a worker that could not start.
        let mut flat = flat;
        let scalars = flat.triangles.len();
        let mut places = (0..40)
            .map(|step| step * (scalars / 40))
            .collect::<Vec<_>>();
        for workers in [2, 3, 8] {
            let per_worker = scalars.div_ceil(workers);
            for worker in 1..workers {
                places.extend([worker * per_worker - 1, worker * per_worker]);
            }
        }
        places.push(scalars - 1);
        let mut refusals = 0;
        for &place in &places {
            let kept = flat.triangles[place];
            for (poison, threads, refused) in [
                (f32::NAN, 1, 0),
                (f32::INFINITY, 2, 0),
                (f32::NEG_INFINITY, 3, 0),
                (f32::NAN, 8, 0),
                (f32::NAN, 8, u64::MAX),
                (f32::INFINITY, 64, 0b1010_1010),
            ] {
                flat.triangles[place] = poison;
                flat.threads = threads;
                HOST_WORKERS_REFUSED.set(refused);
                let checked = format!("{:?}", flat.validate());
                HOST_WORKERS_REFUSED.set(0);
                assert_eq!(
                    checked,
                    format!(
                        "{:?}",
                        Err::<(), _>(MetalError::Layout(
                            "3D f32 packet contains a non-finite value"
                        ))
                    ),
                    "scalar {place}, {threads} threads, refused {refused:#b}"
                );
                refusals += 1;
            }
            flat.triangles[place] = kept;
        }
        for threads in [1, 2, 8, 64] {
            flat.threads = threads;
            assert!(flat.validate().is_ok(), "{threads} threads");
        }
        assert!(refusals > 300, "{refusals} refusals");
    }

    #[test]
    fn three_d_tile_triangles_write_the_per_command_lists_flat_arrays() {
        // The two passes write exactly the offsets and triangles the
        // per-command lists concatenated, per tile and whole, on every
        // tile-list job, and refuse a malformed packet with the same error.
        // A packet's arrays, owned: a frame borrows its job's textures.
        struct Packet {
            triangles: Vec<f32>,
            draw_u32: Vec<u32>,
            tile_offsets: Vec<u32>,
            tile_draws: Vec<u32>,
            first_listed: usize,
            dims: [u32; 3],
            bins: TriangleBins,
        }
        let mut listed = 0_usize;
        let mut packets = Vec::new();
        for (case, (camera, meshes, dots, fine)) in tile_list_jobs().into_iter().enumerate() {
            let draws = tile_list_draws(&meshes, &dots, case);
            let job = ThreeDJob::new(
                &camera,
                &draws,
                crate::bin::Tiling {
                    macro_tile: 32,
                    fine_tile: fine,
                },
            )
            .expect("job");
            for bins in [TriangleBins::PerTile, TriangleBins::Whole] {
                let flat = FlatThreeDFrame::derive_with(&job, bins).expect("packet");
                let dims = [flat.params_u32[0], flat.params_u32[1], flat.params_u32[2]];
                let lists = three_d_tile_triangles_by_lists(
                    &flat.triangles,
                    &flat.draw_u32,
                    &flat.tile_offsets,
                    &flat.tile_draws,
                    dims,
                    bins,
                )
                .expect("lists");
                assert_eq!(
                    (&flat.command_triangles, &flat.tile_triangles),
                    (&lists.0, &lists.1),
                    "case {case} {bins:?}"
                );
                listed += flat.tile_triangles.len();
                packets.push(Packet {
                    first_listed: flat.tile_triangles[0] as usize,
                    triangles: flat.triangles,
                    draw_u32: flat.draw_u32,
                    tile_offsets: flat.tile_offsets,
                    tile_draws: flat.tile_draws,
                    dims,
                    bins,
                });
            }
        }
        assert!(listed > 100_000, "{listed} listed triangles");

        let both = |triangles: &[f32],
                    draw_u32: &[u32],
                    offsets: &[u32],
                    draws: &[u32],
                    dims: [u32; 3],
                    bins: TriangleBins| {
            let ours = three_d_tile_triangles(triangles, draw_u32, offsets, draws, dims, bins, 1);
            let lists =
                three_d_tile_triangles_by_lists(triangles, draw_u32, offsets, draws, dims, bins);
            (format!("{ours:?}"), format!("{lists:?}"))
        };
        let mut refused = 0;
        for packet in &packets {
            // A command naming a draw past the last, a reversed tile range
            // and (per tile) a non-finite corner, rows that end inside the
            // first listed triangle's last corner, and rows that end before
            // that triangle.
            let mut draws = packet.tile_draws.clone();
            let mut offsets = packet.tile_offsets.clone();
            let mut triangles = packet.triangles.clone();
            if let Some(last) = draws.last_mut() {
                *last = (packet.draw_u32.len() / THREE_D_DRAW_U32_STRIDE) as u32;
            }
            let swap = offsets
                .iter()
                .position(|&o| o > 0)
                .expect("a non-empty tile");
            offsets[swap - 1] = offsets[swap] + 1;
            triangles[packet.first_listed * THREE_D_TRIANGLE_STRIDE + 1] = f32::NAN;
            let short = &packet.triangles
                [..packet.first_listed * THREE_D_TRIANGLE_STRIDE + 2 * THREE_D_VERTEX_STRIDE + 1];
            let shorter = &packet.triangles[..packet.first_listed * THREE_D_TRIANGLE_STRIDE];
            for (triangles, offsets, draws) in [
                (packet.triangles.as_slice(), &packet.tile_offsets, &draws),
                (packet.triangles.as_slice(), &offsets, &packet.tile_draws),
                (
                    triangles.as_slice(),
                    &packet.tile_offsets,
                    &packet.tile_draws,
                ),
                (short, &packet.tile_offsets, &packet.tile_draws),
                (shorter, &packet.tile_offsets, &packet.tile_draws),
            ] {
                let (ours, lists) = both(
                    triangles,
                    &packet.draw_u32,
                    offsets,
                    draws,
                    packet.dims,
                    packet.bins,
                );
                assert_eq!(ours, lists, "{:?}", packet.bins);
                if ours.starts_with("Err") {
                    refused += 1;
                }
            }
        }
        // The corners are read per tile only; every other packet refuses.
        assert_eq!(
            refused,
            packets.len() * 2 + 3 * (packets.len() / 2),
            "{refused} refusals"
        );

        // Two tiles, each binned to one draw of one triangle. Draw 1's
        // triangle also reaches tile 0, where only draw 0 is binned: it is
        // listed in its own command alone, never in draw 0's.
        let mut triangles = vec![0.0_f32; 2 * THREE_D_TRIANGLE_STRIDE];
        for (triangle, corners) in [
            [[1.0, 1.0], [5.0, 1.0], [1.0, 5.0]],
            [[2.0, 1.0], [30.0, 1.0], [2.0, 5.0]],
        ]
        .into_iter()
        .enumerate()
        {
            for (corner, [x, y]) in corners.into_iter().enumerate() {
                let base = triangle * THREE_D_TRIANGLE_STRIDE + corner * THREE_D_VERTEX_STRIDE;
                triangles[base] = x;
                triangles[base + 1] = y;
            }
        }
        let mut draw_u32 = vec![0_u32; 2 * THREE_D_DRAW_U32_STRIDE];
        draw_u32[..2].copy_from_slice(&[0, 1]);
        draw_u32[THREE_D_DRAW_U32_STRIDE..THREE_D_DRAW_U32_STRIDE + 2].copy_from_slice(&[1, 1]);
        let packet = (&triangles, &draw_u32, &[0_u32, 1, 2], &[0_u32, 1]);
        let ours = three_d_tile_triangles(
            packet.0,
            packet.1,
            packet.2,
            packet.3,
            [32, 16, 16],
            TriangleBins::PerTile,
            1,
        )
        .expect("two tiles");
        let lists = three_d_tile_triangles_by_lists(
            packet.0,
            packet.1,
            packet.2,
            packet.3,
            [32, 16, 16],
            TriangleBins::PerTile,
        )
        .expect("two tiles");
        assert_eq!(ours, lists);
        assert_eq!(ours, (vec![0, 1, 2], vec![0, 1]));

        // Runs of triangles meeting the same tiles, in three tiles of one
        // row: tile 0 binned to draws 0 and 1, tile 1 to draw 0, tile 2 to
        // draws 0 and 1. Draw 0's triangles 0 to 2 meet tiles 0 and 1 (a
        // run of three), 3 is off screen, 4 meets tiles 0 and 1 again (a
        // run the off-screen one ends), 5 meets tiles 1 and 2, and 6 tiles
        // 0 and 1; draw 1's 7 and 8 meet tiles 0 and 1, a run that does not
        // reach into draw 0's. Each command lists its triangles once, in
        // order; and a packet whose rows end inside triangle 4's last
        // corner refuses after the first run, as the lists do.
        let spans: [[f32; 2]; 9] = [
            [2.0, 20.0],
            [3.0, 19.0],
            [4.0, 18.0],
            [-40.0, -30.0],
            [5.0, 17.0],
            [20.0, 40.0],
            [5.0, 17.0],
            [2.0, 20.0],
            [6.0, 30.0],
        ];
        let mut triangles = vec![0.0_f32; spans.len() * THREE_D_TRIANGLE_STRIDE];
        for (triangle, [lo, hi]) in spans.into_iter().enumerate() {
            for (corner, [x, y]) in [[lo, 1.0], [hi, 1.0], [lo, 5.0]].into_iter().enumerate() {
                let base = triangle * THREE_D_TRIANGLE_STRIDE + corner * THREE_D_VERTEX_STRIDE;
                triangles[base] = x;
                triangles[base + 1] = y;
            }
        }
        let mut draw_u32 = vec![0_u32; 2 * THREE_D_DRAW_U32_STRIDE];
        draw_u32[..2].copy_from_slice(&[0, 7]);
        draw_u32[THREE_D_DRAW_U32_STRIDE..THREE_D_DRAW_U32_STRIDE + 2].copy_from_slice(&[7, 2]);
        let (tile_offsets, tile_draws) = ([0_u32, 2, 3, 5], [0_u32, 1, 0, 0, 1]);
        let short = &triangles[..4 * THREE_D_TRIANGLE_STRIDE + 2 * THREE_D_VERTEX_STRIDE + 1];
        for (triangles, expected) in [
            (
                triangles.as_slice(),
                Some((
                    vec![0, 5, 7, 13, 14, 14],
                    vec![0, 1, 2, 4, 6, 7, 8, 0, 1, 2, 4, 5, 6, 5],
                )),
            ),
            (short, None),
        ] {
            let ours = three_d_tile_triangles(
                triangles,
                &draw_u32,
                &tile_offsets,
                &tile_draws,
                [48, 16, 16],
                TriangleBins::PerTile,
                1,
            );
            let lists = three_d_tile_triangles_by_lists(
                triangles,
                &draw_u32,
                &tile_offsets,
                &tile_draws,
                [48, 16, 16],
                TriangleBins::PerTile,
            );
            assert_eq!(format!("{ours:?}"), format!("{lists:?}"));
            assert_eq!(ours.ok(), expected);
        }
    }

    #[test]
    fn tile_lists_built_on_threads_are_the_lists_of_one_thread() {
        // About 36,000 triangles in bands of tile rows: a mesh listed in
        // every band, then 14,000 dots of two triangles (every 97th behind
        // the camera, listed nowhere), many in two bands. On any threads,
        // also when workers cannot start, per tile and whole, the arrays are
        // the per-command lists, and so is every refusal: a non-finite corner
        // in each band's first and last listed dot, in the mesh's last
        // triangle and in a dot of two bands, a draw whose range overflows,
        // and both at once, in different bands or in one band with the lower
        // dot in a later tile, where the first in draw order is the one
        // refused.
        let camera = Camera::new(CameraConfig {
            resolution: (640, 360),
            samples: 2,
            background: Srgb::from_rgb8(4, 8, 16).to_linear(1.0),
            ..CameraConfig::default()
        })
        .expect("camera");
        let mut state = 0xA409_3822_299F_31D0_u64;
        let mut unit = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1_u64 << 53) as f64
        };
        let (nu, nv) = (81_u32, 51_u32);
        let mut vertices = Vec::new();
        for j in 0..nv {
            for i in 0..nu {
                let x = -7.0 + 14.0 * f64::from(i) / f64::from(nu - 1);
                let y = -4.0 + 8.0 * f64::from(j) / f64::from(nv - 1);
                let color = Srgb::from_rgb8(90, 160, 220).to_linear(0.5 + 0.5 * unit());
                vertices.push(SurfaceVertex::colored(
                    [x, y, 0.3 * (unit() - 0.5)],
                    [0.0, 0.0, 1.0],
                    color,
                ));
            }
        }
        let meshes = vec![SurfaceMesh::from_uv_grid(vertices, (nu, nv)).expect("grid")];
        let dots = (0..14_000)
            .map(|index| {
                let z = if index % 97 == 0 { 1.0e3 } else { unit() - 0.5 };
                (
                    [(unit() - 0.5) * 15.0, (unit() - 0.5) * 8.5, z],
                    0.01 + 0.2 * unit(),
                    index % 2 == 0,
                )
            })
            .collect::<Vec<_>>();
        let draws = tile_list_draws(&meshes, &dots, 1);
        let tiling = crate::bin::Tiling {
            macro_tile: 32,
            fine_tile: 16,
        };
        let job = ThreeDJob::new(&camera, &draws, tiling).expect("job");
        let mut refusals = 0;
        for bins in [TriangleBins::PerTile, TriangleBins::Whole] {
            let flat = FlatThreeDFrame::derive_with(&job, bins).expect("packet");
            let dims = [flat.params_u32[0], flat.params_u32[1], flat.params_u32[2]];
            let ranges = flat.draw_u32.as_chunks::<THREE_D_DRAW_U32_STRIDE>().0;
            let cols = dims[0].div_ceil(dims[2]) as usize;
            let tile_count = flat.tile_offsets.len() - 1;
            let bands = three_d_tile_bands(&flat.tile_offsets, cols, 8);
            assert_eq!(bands.len(), 8, "{bins:?}");
            assert_eq!(bands[0].start, 0);
            assert_eq!(bands.last().map(|band| band.end), Some(tile_count));
            assert!(
                bands
                    .windows(2)
                    .all(|pair| pair[0].end == pair[1].start && pair[0].end % cols == 0),
                "{bands:?}"
            );
            // The draws each band's tiles list, and the bands listing each draw.
            let band_draws = |band: &std::ops::Range<usize>| {
                let lo = flat.tile_offsets[band.start] as usize;
                let hi = flat.tile_offsets[band.end] as usize;
                flat.tile_draws[lo..hi].iter().map(|&draw| draw as usize)
            };
            let mut bands_of_draw = vec![Vec::new(); ranges.len()];
            for (index, band) in bands.iter().enumerate() {
                for draw in band_draws(band) {
                    if bands_of_draw[draw].last() != Some(&index) {
                        bands_of_draw[draw].push(index);
                    }
                }
            }
            assert_eq!(bands_of_draw[0].len(), 8, "the mesh is in every band");
            let straddling = (1..ranges.len())
                .find(|&draw| bands_of_draw[draw].len() == 2 && ranges[draw][1] > 0)
                .expect("a dot in two bands");
            let lists = three_d_tile_triangles_by_lists(
                &flat.triangles,
                &flat.draw_u32,
                &flat.tile_offsets,
                &flat.tile_draws,
                dims,
                bins,
            )
            .expect("lists");
            assert!((&flat.command_triangles, &flat.tile_triangles) == (&lists.0, &lists.1));
            // The job's one thread offers no runs; a frame on 8 threads lists
            // on them, offering 7 runs to workers for the counts and 7 for
            // the lists, and when its lists are per tile, 7 for the
            // triangles' tiles and 7 for the bands' own triangles of its long
            // draws (the mesh's), and its tables are the same. It also bins
            // its draws in runs (counts, then lists), lays the bins out in as
            // many bands, and checks its tile commands in runs.
            assert!(ranges.iter().any(|range| range[1] >= LISTED_DRAW_TRIANGLES));
            assert_eq!(flat.threads, 1);
            HOST_RUNS_OFFERED.set(0);
            drop(FlatThreeDFrame::derive_with(&job, bins).expect("one thread"));
            assert_eq!(HOST_RUNS_OFFERED.get(), 0, "{bins:?}");
            let bin_runs = 8.min(ranges.len() / DRAWS_PER_BIN_WORKER);
            let layout_bands = three_d_tile_bands(&flat.tile_offsets, cols, bin_runs).len();
            let check_runs = 8.min(flat.tile_draws.len() / COMMANDS_PER_CHECK_WORKER);
            assert!(bin_runs > 1 && check_runs > 1, "{bin_runs}, {check_runs}");
            assert_eq!(layout_bands, bin_runs, "{bins:?}");
            let threaded = FlatThreeDFrame::derive_on(&job, bins, 8).expect("8 threads");
            let tile_passes = match bins {
                TriangleBins::PerTile => 4,
                TriangleBins::Whole => 2,
            };
            assert_eq!(
                HOST_RUNS_OFFERED.get(),
                tile_passes * 7 + 3 * (bin_runs - 1) + (check_runs - 1),
                "{bins:?}"
            );
            assert!(frame_tables(&threaded) == frame_tables(&flat), "{bins:?}");
            let ours = |triangles: &[f32], draw_u32: &[u32], threads: usize, refused: u64| {
                HOST_WORKERS_REFUSED.set(refused);
                let ours = three_d_tile_triangles(
                    triangles,
                    draw_u32,
                    &flat.tile_offsets,
                    &flat.tile_draws,
                    dims,
                    bins,
                    threads,
                );
                HOST_WORKERS_REFUSED.set(0);
                ours
            };
            for threads in [2, 3, 5, 8, 13, 64] {
                for refused in [0_u64, 0b10, 0b1010_1010, u64::MAX] {
                    let built = ours(&flat.triangles, &flat.draw_u32, threads, refused);
                    assert!(
                        built.as_ref().ok() == Some(&lists),
                        "{bins:?}, {threads} threads, refused {refused:#b}"
                    );
                }
            }

            // The first dot in draw order a band's tiles list, or its last.
            let in_band = |band: &std::ops::Range<usize>, last: bool| {
                let dots = band_draws(band).filter(|&draw| draw > 0 && ranges[draw][1] > 0);
                if last { dots.max() } else { dots.min() }.expect("a listed dot")
            };
            // Its first triangle's first x, or its last triangle's.
            let poison = |triangles: &mut [f32], draw: usize, last: bool| {
                let [first, count, ..] = ranges[draw];
                let triangle = if last { first + count - 1 } else { first };
                triangles[triangle as usize * THREE_D_TRIANGLE_STRIDE] = f32::NAN;
            };
            let overflow = |draw_u32: &mut [u32], draw: usize| {
                draw_u32[draw * THREE_D_DRAW_U32_STRIDE] = u32::MAX;
            };
            let mut cases = Vec::new();
            if bins == TriangleBins::PerTile {
                let mut poisoned = Vec::new();
                for band in &bands {
                    for last in [false, true] {
                        poisoned.push((in_band(band, last), last));
                    }
                }
                poisoned.extend([(0, true), (straddling, true)]);
                for (draw, last) in poisoned {
                    let mut triangles = flat.triangles.clone();
                    poison(&mut triangles, draw, last);
                    cases.push((triangles, flat.draw_u32.clone(), "triangle corner"));
                }
            }
            let mut draw_u32 = flat.draw_u32.clone();
            overflow(&mut draw_u32, in_band(&bands[5], false));
            cases.push((flat.triangles.clone(), draw_u32, "triangle range"));
            for (poisoned, overflowed) in [(6, 2), (2, 6)] {
                let mut triangles = flat.triangles.clone();
                let mut draw_u32 = flat.draw_u32.clone();
                let poisoned = in_band(&bands[poisoned], false);
                let overflowed = in_band(&bands[overflowed], true);
                poison(&mut triangles, poisoned, false);
                overflow(&mut draw_u32, overflowed);
                // Whole lists read no corner; a draw's range is read first.
                let first = if bins == TriangleBins::Whole || overflowed <= poisoned {
                    "triangle range"
                } else {
                    "triangle corner"
                };
                cases.push((triangles, draw_u32, first));
            }
            // In one band, a dot listed in a later tile than a higher dot, and
            // in no other band: the band refuses in draw order, not in tile
            // order (no other band lists the lower dot to refuse it first).
            let (lower, higher) = {
                let mut highest = 0;
                band_draws(&bands[3])
                    .filter(|&draw| draw > 0 && ranges[draw][1] > 0)
                    .find_map(|draw| {
                        let only_here = bands_of_draw[draw] == [3];
                        let inverted = (draw < highest && only_here).then_some((draw, highest));
                        highest = highest.max(draw);
                        inverted
                    })
                    .expect("a dot listed after a higher one")
            };
            let mut triangles = flat.triangles.clone();
            let mut draw_u32 = flat.draw_u32.clone();
            poison(&mut triangles, lower, false);
            overflow(&mut draw_u32, higher);
            let first = if bins == TriangleBins::Whole {
                "triangle range"
            } else {
                "triangle corner"
            };
            cases.push((triangles, draw_u32, first));
            for (triangles, draw_u32, refusal) in &cases {
                let expected = format!(
                    "{:?}",
                    three_d_tile_triangles_by_lists(
                        triangles,
                        draw_u32,
                        &flat.tile_offsets,
                        &flat.tile_draws,
                        dims,
                        bins,
                    )
                );
                assert!(expected.contains(refusal), "{bins:?}: {expected}");
                for (threads, refused) in [
                    (1, 0_u64),
                    (8, 0),
                    (8, 0b1010_1010),
                    (8, u64::MAX),
                    (64, 0b100),
                ] {
                    assert_eq!(
                        format!("{:?}", ours(triangles, draw_u32, threads, refused)),
                        expected,
                        "{bins:?} {refusal}, {threads} threads, refused {refused:#b}"
                    );
                    refusals += 1;
                }
            }
        }
        assert_eq!(refusals, (8 * 2 + 2 + 4) * 5 + 4 * 5);
    }

    #[test]
    fn three_d_tile_lists_drop_only_triangles_outside_every_tile_pixel() {
        // The host replica of three_d_pixel_in_triangle_bounds: a triangle
        // the per-tile lists leave out must fail it at every pixel of the
        // tile, and the kept ones keep the whole list's order.
        let (mut kept, mut dropped) = (0_usize, 0_usize);
        for (case, (camera, meshes, dots, fine)) in tile_list_jobs().into_iter().enumerate() {
            let draws = tile_list_draws(&meshes, &dots, case);
            let job = ThreeDJob::new(
                &camera,
                &draws,
                crate::bin::Tiling {
                    macro_tile: 32,
                    fine_tile: fine,
                },
            )
            .expect("job");
            let tiled = FlatThreeDFrame::derive_with(&job, TriangleBins::PerTile).expect("tiled");
            let whole = FlatThreeDFrame::derive_with(&job, TriangleBins::Whole).expect("whole");
            assert_eq!(tiled.triangles, whole.triangles);
            assert_eq!(tiled.tile_draws, whole.tile_draws);
            let [width, height, tile, cols] = [0, 1, 2, 3].map(|index| tiled.params_u32[index]);
            for tile_index in 0..tiled.tile_offsets.len() - 1 {
                let (tx, ty) = (tile_index as u32 % cols, tile_index as u32 / cols);
                for command in tiled.tile_offsets[tile_index] as usize
                    ..tiled.tile_offsets[tile_index + 1] as usize
                {
                    let list = |flat: &FlatThreeDFrame| {
                        flat.tile_triangles[flat.command_triangles[command] as usize
                            ..flat.command_triangles[command + 1] as usize]
                            .to_vec()
                    };
                    let (short, full) = (list(&tiled), list(&whole));
                    let mut rest = full.iter();
                    assert!(
                        short.iter().all(|t| rest.any(|u| u == t)),
                        "case {case} tile {tile_index}: kept triangles leave the draw's order"
                    );
                    for &triangle in full.iter().filter(|t| !short.contains(t)) {
                        dropped += 1;
                        let base = triangle as usize * THREE_D_TRIANGLE_STRIDE;
                        let corner = |c: usize, axis: usize| {
                            tiled.triangles[base + c * THREE_D_VERTEX_STRIDE + axis]
                        };
                        let xs = [corner(0, 0), corner(1, 0), corner(2, 0)];
                        let ys = [corner(0, 1), corner(1, 1), corner(2, 1)];
                        let (x_lo, x_hi) = (
                            xs[0].min(xs[1].min(xs[2])).floor(),
                            xs[0].max(xs[1].max(xs[2])).ceil(),
                        );
                        let (y_lo, y_hi) = (
                            ys[0].min(ys[1].min(ys[2])).floor(),
                            ys[0].max(ys[1].max(ys[2])).ceil(),
                        );
                        for py in ty * tile..((ty + 1) * tile).min(height) {
                            for px in tx * tile..((tx + 1) * tile).min(width) {
                                let inside = px as f32 >= x_lo
                                    && py as f32 >= y_lo
                                    && (px as f32) < x_hi
                                    && (py as f32) < y_hi;
                                assert!(
                                    !inside,
                                    "case {case}: dropped triangle {triangle} reaches pixel ({px}, {py})"
                                );
                            }
                        }
                    }
                    kept += short.len();
                }
            }
        }
        assert!(
            dropped > 10_000,
            "the lists dropped {dropped} triangle visits"
        );
        assert!(kept > 1_000, "the lists kept {kept} triangle visits");
    }

    #[test]
    fn metal_three_d_tile_lists_render_the_whole_draw_bytes() {
        // The same kernel over per-tile lists and over whole draws (the
        // kernel's behaviour before the lists) must write the same raw
        // RGBA16F bytes, supersampled or not, depth-tested or not.
        if !MetalRenderer::is_available() {
            return;
        }
        let mut renderer = MetalRenderer::new().expect("Metal renderer");
        for (case, (camera, meshes, dots, fine)) in tile_list_jobs().into_iter().enumerate() {
            let draws = tile_list_draws(&meshes, &dots, case);
            let job = ThreeDJob::new(
                &camera,
                &draws,
                crate::bin::Tiling {
                    macro_tile: 32,
                    fine_tile: fine,
                },
            )
            .expect("job");
            let layout = job.layout().expect("layout");
            let mut frames = Vec::new();
            for bins in [TriangleBins::PerTile, TriangleBins::Whole] {
                let flat = FlatThreeDFrame::derive_with(&job, bins).expect("packet");
                renderer
                    .dispatch_three_d(&flat, layout.total_bytes())
                    .expect("dispatch");
                let mut frame = FrameBuffer::new(layout.clone());
                renderer
                    .raw_surface
                    .as_ref()
                    .expect("raw surface")
                    .buffer
                    .read_u8(frame.as_bytes_mut())
                    .expect("read back");
                frames.push(frame);
            }
            let background = frames[1]
                .as_bytes()
                .as_chunks::<8>()
                .0
                .iter()
                .filter(|pixel| **pixel == frames[1].as_bytes()[..8])
                .count();
            assert!(
                background < frames[1].as_bytes().len() / 8,
                "case {case} drew something"
            );
            assert!(
                frames[0].as_bytes() == frames[1].as_bytes(),
                "case {case}: per-tile lists change the frame"
            );
        }
    }

    #[test]
    fn metal_three_d_tables_kept_between_frames_render_what_new_buffers_render() {
        // One renderer draws every tile-list job and back again, so its kept
        // tables are written over by smaller ones (stale scalars left past
        // each table's end) and replaced for larger ones. Each frame's raw
        // RGBA16F bytes must be a new renderer's. A table's buffer is
        // replaced only when the table does not fit, by one with a quarter
        // more scalars, and never shrinks.
        if !MetalRenderer::is_available() {
            return;
        }
        let jobs = tile_list_jobs();
        let draws = jobs
            .iter()
            .enumerate()
            .map(|(case, (_, meshes, dots, _))| tile_list_draws(meshes, dots, case))
            .collect::<Vec<_>>();
        let three_d = jobs
            .iter()
            .zip(&draws)
            .map(|((camera, _, _, fine), draws)| {
                let tiling = crate::bin::Tiling {
                    macro_tile: 32,
                    fine_tile: *fine,
                };
                ThreeDJob::new(camera, draws, tiling).expect("job")
            })
            .collect::<Vec<_>>();
        let fresh = three_d
            .iter()
            .map(|job| {
                let mut renderer = MetalRenderer::new().expect("Metal renderer");
                assert_eq!(renderer.resident_table_bytes(), 0);
                renderer.render_three_d_raw(job).expect("frame").0
            })
            .collect::<Vec<_>>();
        let mut kept = MetalRenderer::new().expect("Metal renderer");
        let mut model = [0_usize; THREE_D_TABLES];
        let (mut replaced, mut written_over, mut frames) = (0, 0, 0);
        let cases = (0..three_d.len())
            .chain((0..three_d.len()).rev())
            .chain([0, 3, 1]);
        for case in cases {
            let flat = FlatThreeDFrame::derive(&three_d[case]).expect("packet");
            // An empty table is bound as one zero.
            let scalars = [
                flat.params_u32.len(),
                flat.params_f32.len(),
                flat.triangles.len().max(1),
                flat.draw_u32.len().max(1),
                flat.draw_f32.len().max(1),
                flat.tile_offsets.len(),
                flat.tile_draws.len().max(1),
                flat.command_triangles.len(),
                flat.tile_triangles.len().max(1),
                flat.texture_u32.len().max(1),
                flat.triangle_slabs.len().max(1),
            ];
            for (bytes, scalars) in model.iter_mut().zip(scalars) {
                if *bytes >= scalars * 4 {
                    written_over += 1;
                } else {
                    *bytes = (scalars + scalars / 4) * 4;
                    replaced += 1;
                }
            }
            let (frame, _) = kept.render_three_d_raw(&three_d[case]).expect("frame");
            let background = frame
                .as_bytes()
                .as_chunks::<8>()
                .0
                .iter()
                .filter(|pixel| **pixel == frame.as_bytes()[..8])
                .count();
            assert!(background < frame.as_bytes().len() / 8, "case {case} drew");
            assert!(
                frame.as_bytes() == fresh[case].as_bytes(),
                "case {case}: kept tables change the frame"
            );
            let held = kept
                .resident_tables
                .iter()
                .map(|slot| slot.as_ref().map_or(0, SharedBuffer::len_bytes))
                .collect::<Vec<_>>();
            assert_eq!(held, model, "case {case}");
            assert_eq!(kept.resident_table_bytes(), model.iter().sum::<usize>());
            frames += 1;
        }
        assert_eq!(frames, 13);
        // The first frame makes every buffer; later ones replace some and
        // write over others (the largest frame's tables fit the smaller).
        assert!(replaced > THREE_D_TABLES, "{replaced} replaced");
        assert!(
            written_over > 5 * THREE_D_TABLES,
            "{written_over} written over"
        );
    }

    #[test]
    fn metal_three_d_stays_within_the_cpu_routes_measured_distance() {
        // An oracle outside the kernel. Before the per-tile lists (at
        // 6f786e77) the Metal RGBA8 frames of these jobs differed from the
        // CPU route's by at most 6 levels in at most 5 bytes per job
        // (boundary supersampling decided in f32 against f64). A kernel
        // that skipped or repeated a listed triangle moves whole triangles
        // of these random colours and breaks the bound by far.
        if !MetalRenderer::is_available() {
            return;
        }
        let mut renderer = MetalRenderer::new().expect("Metal renderer");
        for (case, (camera, meshes, dots, fine)) in tile_list_jobs().into_iter().enumerate() {
            let draws = tile_list_draws(&meshes, &dots, case);
            let job = ThreeDJob::new(
                &camera,
                &draws,
                crate::bin::Tiling {
                    macro_tile: 32,
                    fine_tile: fine,
                },
            )
            .expect("job");
            let cpu = render_cpu_three_d_rgba8(&job, 4).expect("CPU frame");
            let (metal, _) = renderer.render_three_d_rgba8(&job).expect("Metal frame");
            assert_eq!(cpu.as_bytes().len(), metal.as_bytes().len());
            let deltas = cpu
                .as_bytes()
                .iter()
                .zip(metal.as_bytes())
                .map(|(a, b)| a.abs_diff(*b))
                .collect::<Vec<_>>();
            let largest = deltas.iter().copied().max().unwrap_or(0);
            let differing = deltas.iter().filter(|delta| **delta > 0).count();
            assert!(
                largest <= 8 && differing <= 32,
                "case {case}: largest byte delta {largest}, {differing} bytes differ"
            );
        }
    }

    /// Noise RGBA8, every tenth texel transparent and the rest partly so.
    fn noise_texture(
        width: u32,
        height: u32,
        seed: u64,
        encoding: crate::texture::TextureEncoding,
    ) -> Texture {
        let mut state = seed;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut rgba = Vec::new();
        for index in 0..width * height {
            for _ in 0..3 {
                rgba.push((next() >> 56) as u8);
            }
            let alpha = 96 + (next() >> 57) as u8;
            rgba.push(if index % 10 == 3 { 0 } else { alpha });
        }
        Texture::from_rgba8(width, height, &rgba, encoding).expect("texture")
    }

    /// A textured quad: `half` extents about `center`, tilted in depth by
    /// `tilt` per unit of x, UV from `uv[0]` to `uv[1]` on both axes, the
    /// left edge's normal and the right edge's.
    fn textured_quad(
        center: [f64; 3],
        half: [f64; 2],
        tilt: f64,
        uv: [f64; 2],
        normals: [[f64; 3]; 2],
        opacity: f64,
    ) -> SurfaceMesh {
        let corner = |sx: f64, sy: f64| {
            [
                center[0] + sx * half[0],
                center[1] + sy * half[1],
                center[2] + sx * tilt,
            ]
        };
        SurfaceMesh::from_uv_grid(
            vec![
                SurfaceVertex::textured(corner(-1.0, 1.0), normals[0], [uv[0], uv[0]], opacity),
                SurfaceVertex::textured(corner(-1.0, -1.0), normals[0], [uv[0], uv[1]], opacity),
                SurfaceVertex::textured(corner(1.0, 1.0), normals[1], [uv[1], uv[0]], opacity),
                SurfaceVertex::textured(corner(1.0, -1.0), normals[1], [uv[1], uv[1]], opacity),
            ],
            (2, 2),
        )
        .expect("quad")
    }

    #[test]
    fn metal_textured_surfaces_stay_within_the_cpu_routes_measured_distance() {
        // An oracle outside the kernel: FrankenManim's CPU route samples the
        // same textures in f64. Textured images (unlit, painter order) and
        // lit surfaces with a dark texture, zero-alpha discard and opacity,
        // under every wrap mode with UV past [0, 1], tilted in depth, beside
        // Gouraud triangles and a glow dot, at one, two and four samples a
        // side.
        use crate::texture::{SamplerPolicy, TextureEncoding, TextureWrap};
        use crate::three_d::SurfaceMaterial;

        if !MetalRenderer::is_available() {
            return;
        }
        let mut renderer = MetalRenderer::new().expect("Metal renderer");
        let noise = noise_texture(7, 5, 0x9E37_79B9_7F4A_7C15, TextureEncoding::Srgb);
        let small = noise_texture(3, 2, 0xD1B5_4A32_D192_ED03, TextureEncoding::Linear);
        let fine = noise_texture(32, 24, 0x8CB9_2BA7_2F3D_8DD7, TextureEncoding::Srgb);
        let dark = noise_texture(5, 4, 0x2545_F491_4F6C_DD1D, TextureEncoding::Srgb);
        let wraps = [
            (TextureWrap::Repeat, TextureWrap::Repeat),
            (TextureWrap::ClampToEdge, TextureWrap::MirroredRepeat),
            (TextureWrap::MirroredRepeat, TextureWrap::ClampToEdge),
        ];
        let facing = [[0.0, 0.0, 1.0]; 2];
        let outward = [[-0.9, 0.0, 0.45], [0.9, 0.0, 0.45]];
        let image = textured_quad(
            [-2.5, 1.0, 0.0],
            [3.0, 2.2],
            0.6,
            [-0.75, 1.75],
            facing,
            0.85,
        );
        let lit = textured_quad(
            [2.5, -0.5, 0.3],
            [3.2, 2.6],
            -0.8,
            [-0.4, 1.3],
            outward,
            1.0,
        );
        let backdrop = textured_quad([0.0, 0.0, -0.5], [6.5, 3.8], 0.0, [0.0, 1.0], facing, 0.6);
        let white = Srgb::from_rgb8(255, 255, 255).to_linear(0.9);
        let colored = SurfaceMesh::new(
            vec![
                SurfaceVertex::colored([-1.0, -3.0, 0.2], [0.0, 0.0, 1.0], white),
                SurfaceVertex::colored([1.5, -2.5, 0.2], [0.0, 0.0, 1.0], white),
                SurfaceVertex::colored([0.0, 2.0, 0.2], [0.0, 0.0, 1.0], white),
            ],
            vec![0, 1, 2],
        )
        .expect("triangle");
        let mut worst = (0_u8, 0_usize);
        for (case, &(resolution, samples, fine_tile)) in [
            ((96_u32, 72_u32), 1_u8, 8_u32),
            ((80, 64), 2, 8),
            ((64, 48), 4, 16),
            ((101, 67), 2, 16),
            ((120, 90), 1, 16),
            ((72, 54), 4, 8),
        ]
        .iter()
        .enumerate()
        {
            let camera = Camera::new(CameraConfig {
                resolution,
                samples,
                background: Srgb::from_rgb8(4, 8, 16).to_linear(1.0),
                ..CameraConfig::default()
            })
            .expect("camera");
            let (wrap_u, wrap_v) = wraps[case % wraps.len()];
            let sampler = SamplerPolicy { wrap_u, wrap_v };
            let tiling = crate::bin::Tiling {
                macro_tile: 32,
                fine_tile,
            };
            let draws_with = |with_dark: bool, sampler: SamplerPolicy| {
                [
                    ThreeDDraw::Surface(SurfaceDraw {
                        material: SurfaceMaterial::Texture(TextureMaterial {
                            light: &fine,
                            dark: None,
                            sampler,
                            discard_transparent: false,
                        }),
                        ..SurfaceDraw::image(&backdrop, &fine)
                    }),
                    ThreeDDraw::Surface(SurfaceDraw::new(&colored)),
                    ThreeDDraw::Surface(SurfaceDraw {
                        material: SurfaceMaterial::Texture(TextureMaterial {
                            light: &noise,
                            dark: None,
                            sampler,
                            discard_transparent: false,
                        }),
                        ..SurfaceDraw::image(&image, &noise)
                    }),
                    ThreeDDraw::Surface(SurfaceDraw {
                        material: SurfaceMaterial::Texture(TextureMaterial {
                            light: &small,
                            dark: with_dark.then_some(&dark),
                            sampler,
                            discard_transparent: true,
                        }),
                        shading: [0.4, 0.3, 0.5],
                        depth_test: true,
                        ..SurfaceDraw::new(&lit)
                    }),
                    ThreeDDraw::TrueDot(TrueDotDraw::glow([0.5, 0.2, 1.0], 0.9, white)),
                ]
            };
            let draws = draws_with(true, sampler);
            let job = ThreeDJob::new(&camera, &draws, tiling).expect("job");
            let cpu = render_cpu_three_d_rgba8(&job, 4).expect("CPU frame");
            let (metal, report) = renderer.render_three_d_rgba8(&job).expect("Metal frame");
            assert_eq!(cpu.as_bytes().len(), metal.as_bytes().len());
            let deltas = cpu
                .as_bytes()
                .iter()
                .zip(metal.as_bytes())
                .map(|(a, b)| a.abs_diff(*b))
                .collect::<Vec<_>>();
            let largest = deltas.iter().copied().max().unwrap_or(0);
            let differing = deltas.iter().filter(|delta| **delta > 0).count();
            println!(
                "case {case} {resolution:?} x{samples}: largest byte delta {largest}, \
                 {differing} of {} bytes differ, {} bytes uploaded",
                deltas.len(),
                report.upload_bytes
            );
            worst = (worst.0.max(largest), worst.1.max(differing));
            assert!(
                largest <= 8 && differing <= 64,
                "case {case}: largest byte delta {largest}, {differing} bytes differ"
            );
            // The job exercises what it claims to: the dark texture and,
            // past [0, 1], the wrap mode change the CPU route's frame.
            let undarkened = draws_with(false, sampler);
            let job = ThreeDJob::new(&camera, &undarkened, tiling).expect("job");
            let without = render_cpu_three_d_rgba8(&job, 4).expect("CPU frame");
            assert_ne!(
                without.as_bytes(),
                cpu.as_bytes(),
                "case {case}: the dark texture shows"
            );
            if case % wraps.len() != 0 {
                let repeated = draws_with(true, SamplerPolicy::default());
                let job = ThreeDJob::new(&camera, &repeated, tiling).expect("job");
                let repeat = render_cpu_three_d_rgba8(&job, 4).expect("CPU frame");
                assert_ne!(
                    repeat.as_bytes(),
                    cpu.as_bytes(),
                    "case {case}: the wrap shows"
                );
            }
        }
        println!(
            "worst: largest byte delta {}, {} bytes differ",
            worst.0, worst.1
        );
    }

    #[test]
    fn a_textured_packet_uploads_each_texture_once_and_names_its_rows() {
        use crate::texture::{SamplerPolicy, TextureEncoding, TextureWrap};
        use crate::three_d::SurfaceMaterial;

        let camera = Camera::new(CameraConfig {
            resolution: (32, 24),
            samples: 1,
            ..CameraConfig::default()
        })
        .expect("camera");
        let shared = noise_texture(4, 3, 1, TextureEncoding::Linear);
        let light = noise_texture(2, 2, 2, TextureEncoding::Linear);
        let dark = noise_texture(3, 1, 3, TextureEncoding::Linear);
        let facing = [[0.0, 0.0, 1.0]; 2];
        let quad = textured_quad([0.0, 0.0, 0.0], [4.0, 3.0], 0.0, [0.0, 1.0], facing, 1.0);
        let white = Srgb::from_rgb8(255, 255, 255).to_linear(1.0);
        let colored = SurfaceMesh::new(
            vec![
                SurfaceVertex::colored([-1.0, -1.0, 0.1], [0.0, 0.0, 1.0], white),
                SurfaceVertex::colored([1.0, -1.0, 0.1], [0.0, 0.0, 1.0], white),
                SurfaceVertex::colored([0.0, 1.0, 0.1], [0.0, 0.0, 1.0], white),
            ],
            vec![0, 1, 2],
        )
        .expect("triangle");
        let draws = [
            ThreeDDraw::Surface(SurfaceDraw::image(&quad, &shared)),
            ThreeDDraw::Surface(SurfaceDraw::image(&quad, &shared)),
            ThreeDDraw::Surface(SurfaceDraw::new(&colored)),
            ThreeDDraw::Surface(SurfaceDraw {
                material: SurfaceMaterial::Texture(TextureMaterial {
                    light: &light,
                    dark: Some(&dark),
                    sampler: SamplerPolicy {
                        wrap_u: TextureWrap::MirroredRepeat,
                        wrap_v: TextureWrap::ClampToEdge,
                    },
                    discard_transparent: true,
                }),
                ..SurfaceDraw::new(&quad)
            }),
        ];
        let job = ThreeDJob::new(
            &camera,
            &draws,
            crate::bin::Tiling {
                macro_tile: 32,
                fine_tile: 8,
            },
        )
        .expect("job");
        let flat = FlatThreeDFrame::derive(&job).expect("packet");

        let texels = flat.texels().expect("texels");
        assert_eq!(texels.len(), (12 + 4 + 3) * 4, "each texture once");
        assert_eq!(&texels[..4], &shared.premultiplied_texels()[0]);
        assert_eq!(&texels[48..52], &light.premultiplied_texels()[0]);
        assert_eq!(&texels[64..68], &dark.premultiplied_texels()[0]);
        assert_eq!(
            flat.texel_key(),
            [&shared, &light, &dark].map(|texture| (
                texture.digest(),
                texture.width(),
                texture.height()
            )),
            "the texels' key names each texture in their order"
        );
        let rows = flat
            .draw_u32
            .as_chunks::<THREE_D_DRAW_U32_STRIDE>()
            .0
            .iter()
            .map(|draw| (draw[2], draw[4]))
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [
                (THREE_D_SHADER_TEXTURE, 0),
                (THREE_D_SHADER_TEXTURE, 1),
                (THREE_D_SHADER_GOURAUD, THREE_D_NO_TEXTURE),
                (THREE_D_SHADER_TEXTURE, 2),
            ]
        );
        assert_eq!(
            flat.texture_u32,
            [
                0,
                4,
                3,
                THREE_D_NO_TEXTURE,
                0,
                0,
                0,
                0,
                0,
                4,
                3,
                THREE_D_NO_TEXTURE,
                0,
                0,
                0,
                0,
                12,
                2,
                2,
                16,
                3,
                1,
                2 | 1 << 4,
                1,
            ]
        );
        let scalars = [
            flat.params_u32.len(),
            flat.params_f32.len(),
            flat.triangles.len(),
            flat.draw_u32.len(),
            flat.draw_f32.len(),
            flat.tile_offsets.len(),
            flat.tile_draws.len(),
            flat.command_triangles.len(),
            flat.tile_triangles.len(),
            flat.texture_u32.len(),
            flat.triangle_slabs.len(),
            texels.len(),
        ];
        assert_eq!(
            flat.upload_bytes(false).expect("bytes"),
            4 * scalars.iter().sum::<usize>(),
            "the texture tables are uploaded"
        );
        assert_eq!(
            flat.upload_bytes(true).expect("bytes"),
            4 * (scalars.iter().sum::<usize>() - texels.len()),
            "texels a renderer kept are not uploaded again"
        );

        // Rows that would read past the texels, or a textured draw without
        // a row, are refused before any dispatch.
        let mut past = FlatThreeDFrame::derive(&job).expect("packet");
        past.texture_u32[16] = 18;
        assert!(matches!(
            past.validate(),
            Err(MetalError::Layout("3D texture row"))
        ));
        let mut unnamed = FlatThreeDFrame::derive(&job).expect("packet");
        unnamed.draw_u32[THREE_D_DRAW_U32_STRIDE + 4] = THREE_D_NO_TEXTURE;
        assert!(matches!(
            unnamed.validate(),
            Err(MetalError::Layout("3D draw texture row"))
        ));
        let mut wrapped = FlatThreeDFrame::derive(&job).expect("packet");
        wrapped.texture_u32[6] = 3;
        assert!(matches!(
            wrapped.validate(),
            Err(MetalError::Layout("3D texture row"))
        ));
    }

    #[test]
    fn a_frame_sampling_the_same_textures_keeps_their_texels_on_the_device() {
        // FL-033: the renderer keeps the last 3D frame's texels and binds
        // them for a frame that samples the same textures (equal content
        // digests and sizes, in the same order), uploading the rest. The
        // oracle is a fresh renderer, which uploads everything: every frame
        // must equal its frame byte for byte, through the raw and the RGBA8
        // routes.
        use crate::texture::{SamplerPolicy, TextureEncoding};
        use crate::three_d::SurfaceMaterial;

        if !MetalRenderer::is_available() {
            return;
        }
        let fine = noise_texture(32, 24, 0x8CB9_2BA7_2F3D_8DD7, TextureEncoding::Srgb);
        let noise = noise_texture(7, 5, 0x9E37_79B9_7F4A_7C15, TextureEncoding::Srgb);
        let dark = noise_texture(5, 4, 0x2545_F491_4F6C_DD1D, TextureEncoding::Linear);
        // The same size as `noise`, other texels.
        let other = noise_texture(7, 5, 0xD1B5_4A32_D192_ED03, TextureEncoding::Srgb);
        let camera = Camera::new(CameraConfig {
            resolution: (96, 72),
            samples: 2,
            background: Srgb::from_rgb8(4, 8, 16).to_linear(1.0),
            ..CameraConfig::default()
        })
        .expect("camera");
        let tiling = crate::bin::Tiling {
            macro_tile: 32,
            fine_tile: 8,
        };
        let facing = [[0.0, 0.0, 1.0]; 2];
        // Two quads, moved by `shift` (a pan).
        let quads = |shift: f64| {
            (
                textured_quad(
                    [-2.0 + shift, 0.5, 0.0],
                    [3.0, 2.2],
                    0.4,
                    [-0.5, 1.5],
                    facing,
                    0.9,
                ),
                textured_quad(
                    [2.0 + shift, -0.5, 0.3],
                    [2.5, 2.0],
                    -0.3,
                    [0.0, 1.0],
                    facing,
                    1.0,
                ),
            )
        };
        fn draws<'a>(
            back: &'a SurfaceMesh,
            front: &'a SurfaceMesh,
            first: &'a Texture,
            second: &'a Texture,
            dark: &'a Texture,
        ) -> [ThreeDDraw<'a>; 2] {
            [
                ThreeDDraw::Surface(SurfaceDraw::image(back, first)),
                ThreeDDraw::Surface(SurfaceDraw {
                    material: SurfaceMaterial::Texture(TextureMaterial {
                        light: second,
                        dark: Some(dark),
                        sampler: SamplerPolicy::default(),
                        discard_transparent: true,
                    }),
                    shading: [0.4, 0.3, 0.5],
                    ..SurfaceDraw::new(front)
                }),
            ]
        }
        let texel_bytes = |textures: &[&Texture]| {
            16 * textures
                .iter()
                .map(|texture| (texture.width() * texture.height()) as usize)
                .sum::<usize>()
        };
        let mut renderer = MetalRenderer::new().expect("Metal renderer");
        assert_eq!(renderer.resident_texel_bytes(), 0, "nothing before a frame");
        // Each frame through the kept renderer and a fresh one: equal bytes;
        // the upload smaller by exactly the texels when they were kept.
        let mut frame =
            |job: &ThreeDJob<'_>, raw: bool, kept: bool, textures: &[&Texture], step: &str| {
                let mut fresh = MetalRenderer::new().expect("Metal renderer");
                let ((ours, report), (theirs, reference)) = if raw {
                    (
                        renderer.render_three_d_raw(job).expect("Metal frame"),
                        fresh.render_three_d_raw(job).expect("Metal frame"),
                    )
                } else {
                    (
                        renderer.render_three_d_rgba8(job).expect("Metal frame"),
                        fresh.render_three_d_rgba8(job).expect("Metal frame"),
                    )
                };
                assert_eq!(ours.as_bytes(), theirs.as_bytes(), "{step}: the frame");
                let saved = if kept { texel_bytes(textures) } else { 0 };
                assert_eq!(
                    report.upload_bytes + saved,
                    reference.upload_bytes,
                    "{step}: the upload"
                );
                assert_eq!(
                    renderer.resident_texel_bytes(),
                    texel_bytes(textures),
                    "{step}: the kept texels"
                );
                ours.as_bytes().to_vec()
            };

        let (back, front) = quads(0.0);
        let job = ThreeDJob::new(&camera, &draws(&back, &front, &fine, &noise, &dark), tiling)
            .expect("job");
        let first = frame(
            &job,
            false,
            false,
            &[&fine, &noise, &dark],
            "the first frame",
        );

        // A pan: the same textures, kept, through both routes.
        let (back, front) = quads(0.7);
        let job = ThreeDJob::new(&camera, &draws(&back, &front, &fine, &noise, &dark), tiling)
            .expect("job");
        let panned = frame(&job, false, true, &[&fine, &noise, &dark], "a pan");
        assert_ne!(panned, first, "the pan moved the quads");
        frame(&job, true, true, &[&fine, &noise, &dark], "the raw route");

        // Other textures with the same content: kept.
        let (fine2, noise2, dark2) = (fine.clone(), noise.clone(), dark.clone());
        let job = ThreeDJob::new(
            &camera,
            &draws(&back, &front, &fine2, &noise2, &dark2),
            tiling,
        )
        .expect("job");
        frame(&job, false, true, &[&fine, &noise, &dark], "equal textures");

        // One texture of the same size with other texels: uploaded.
        let job = ThreeDJob::new(&camera, &draws(&back, &front, &fine, &other, &dark), tiling)
            .expect("job");
        let changed = frame(
            &job,
            false,
            false,
            &[&fine, &other, &dark],
            "another texture",
        );
        assert_ne!(changed, panned, "the other texture shows");

        // The same textures in another order: uploaded, at their new places.
        let job = ThreeDJob::new(&camera, &draws(&back, &front, &other, &fine, &dark), tiling)
            .expect("job");
        frame(&job, false, false, &[&other, &fine, &dark], "another order");
        frame(
            &job,
            false,
            true,
            &[&other, &fine, &dark],
            "that order again",
        );

        // A frame without textures, then the textures again: uploaded.
        let plain = [ThreeDDraw::TrueDot(TrueDotDraw::glow(
            [0.5, 0.2, 1.0],
            0.9,
            Srgb::from_rgb8(255, 255, 255).to_linear(0.9),
        ))];
        let job = ThreeDJob::new(&camera, &plain, tiling).expect("job");
        frame(&job, false, false, &[], "no textures");
        let job = ThreeDJob::new(&camera, &draws(&back, &front, &other, &fine, &dark), tiling)
            .expect("job");
        frame(
            &job,
            false,
            false,
            &[&other, &fine, &dark],
            "the textures again",
        );

        // FrankenLife FL-033: textures built without hashing their texels
        // draw the hashed textures' frame. Their texels are kept while a
        // frame samples the same builds or their clones, and uploaded for a
        // rebuild of equal texels, whose digest is its own.
        let unhashed = |texture: &Texture| {
            Texture::from_premultiplied_linear_unhashed(
                texture.width(),
                texture.height(),
                texture.premultiplied_texels().to_vec(),
            )
            .expect("valid texels")
        };
        let (fine3, other3, dark3) = (unhashed(&fine), unhashed(&other), unhashed(&dark));
        let job = ThreeDJob::new(
            &camera,
            &draws(&back, &front, &fine3, &other3, &dark3),
            tiling,
        )
        .expect("job");
        let built = frame(
            &job,
            false,
            false,
            &[&fine3, &other3, &dark3],
            "unhashed textures",
        );
        assert_eq!(built, changed, "the hashed textures' frame");
        frame(
            &job,
            true,
            true,
            &[&fine3, &other3, &dark3],
            "the same builds",
        );
        let (fine4, other4, dark4) = (fine3.clone(), other3.clone(), dark3.clone());
        let job = ThreeDJob::new(
            &camera,
            &draws(&back, &front, &fine4, &other4, &dark4),
            tiling,
        )
        .expect("job");
        frame(
            &job,
            false,
            true,
            &[&fine4, &other4, &dark4],
            "their clones",
        );
        let rebuilt = unhashed(&other);
        let job = ThreeDJob::new(
            &camera,
            &draws(&back, &front, &fine4, &rebuilt, &dark4),
            tiling,
        )
        .expect("job");
        let again = frame(
            &job,
            false,
            false,
            &[&fine4, &rebuilt, &dark4],
            "a rebuild of equal texels",
        );
        assert_eq!(again, changed, "the rebuild's frame");
    }

    #[test]
    fn a_bloom_on_the_device_is_the_cpu_routes_bloom_bit_for_bit() {
        // FrankenLife FL-019: the Metal route blooms its raw surface with the
        // CPU route's arithmetic. The oracle is the CPU bloom of the Metal
        // route's own unbloomed raw frame, which keeps the raster's own
        // CPU/Metal distance out of the comparison. Raw and RGBA8 frames are
        // equal byte for byte, the upload is larger by exactly the bloom's
        // inputs, the row sums stay on the device, and a later frame without
        // a bloom is unbloomed.
        use crate::bloom::Bloom;
        use crate::texture::TextureEncoding;

        if !MetalRenderer::is_available() {
            return;
        }
        let texture = noise_texture(32, 24, 0x8CB9_2BA7_2F3D_8DD7, TextureEncoding::Srgb);
        // Not a multiple of the 16-pixel groups.
        let camera = Camera::new(CameraConfig {
            resolution: (100, 70),
            samples: 2,
            background: Srgb::from_rgb8(2, 3, 8).to_linear(1.0),
            ..CameraConfig::default()
        })
        .expect("camera");
        let tiling = crate::bin::Tiling {
            macro_tile: 32,
            fine_tile: 8,
        };
        let quad = textured_quad(
            [-1.5, 0.3, 0.0],
            [2.5, 2.0],
            0.2,
            [-0.5, 1.5],
            [[0.0, 0.0, 1.0]; 2],
            0.9,
        );
        let white = Srgb::from_rgb8(255, 255, 255).to_linear(1.0);
        let draws = [
            ThreeDDraw::Surface(SurfaceDraw::image(&quad, &texture)),
            ThreeDDraw::TrueDot(TrueDotDraw::glow([1.8, 0.4, 0.5], 0.3, white)),
            ThreeDDraw::TrueDot(TrueDotDraw::glow([2.4, -1.1, 0.5], 0.08, white)),
            // Across the right edge, so the edges' clamping shows.
            ThreeDDraw::TrueDot(TrueDotDraw::glow([5.6, 0.0, 0.5], 0.5, white)),
        ];
        let rgba8 = |raw: &FrameBuffer| {
            let layout = FrameLayout::tight(PixelFormat::Rgba8, 100, 70).expect("layout");
            let mut output = FrameBuffer::new(layout);
            fmn_frame::convert::rgba16f_to_rgba8(raw, &mut output).expect("converts");
            output
        };
        let mut renderer = MetalRenderer::new().expect("Metal renderer");
        let plain = ThreeDJob::new(&camera, &draws, tiling).expect("job");
        let (raw, _) = renderer.render_three_d_raw(&plain).expect("Metal frame");
        assert_eq!(renderer.bloom_scratch_bytes(), 0, "nothing before a bloom");
        for (strength, sigma) in [(0.15, 3.0), (0.6, 1.0), (1.0, 7.5)] {
            let bloom = Bloom::new(strength, sigma).expect("bloom");
            let mut expected = raw.clone();
            bloom.apply(&mut expected, 3).expect("blooms");
            let bloomed = ThreeDJob::new(&camera, &draws, tiling)
                .expect("job")
                .with_bloom(bloom.clone());
            let (unbloomed, before) = renderer.render_three_d_raw(&plain).expect("Metal frame");
            assert_eq!(unbloomed.as_bytes(), raw.as_bytes(), "{strength}: no bloom");
            let (ours, report) = renderer.render_three_d_raw(&bloomed).expect("Metal frame");
            assert_eq!(ours.as_bytes(), expected.as_bytes(), "{strength}: raw");
            assert_ne!(ours.as_bytes(), raw.as_bytes(), "{strength}: it blooms");
            assert_eq!(
                report.upload_bytes,
                // One band: its ten sizes; the taps; the mix.
                before.upload_bytes + 40 + 4 * bloom.taps().len() + 8,
                "{strength}: the upload"
            );
            let ring = 70.min(128 + 2 * bloom.radius());
            assert_eq!(renderer.bloom_scratch_bytes(), 100 * ring * 16);
            let (frame, _) = renderer
                .render_three_d_rgba8(&bloomed)
                .expect("Metal frame");
            assert_eq!(
                frame.as_bytes(),
                rgba8(&expected).as_bytes(),
                "{strength}: RGBA8"
            );
            // The CPU route blooms its own raster the same way.
            let mut cpu = plain.render(2).expect("CPU frame");
            bloom.apply(&mut cpu, 2).expect("blooms");
            assert_eq!(
                bloomed.render(2).expect("CPU frame").as_bytes(),
                cpu.as_bytes(),
                "{strength}: CPU"
            );
        }
    }

    #[test]
    fn a_bloom_on_the_device_rounds_every_value_as_the_cpu_does_in_bands_of_any_height() {
        // A raster's few distinct values rarely sit where one rounding more
        // or less shows in half precision. Here every channel of a 256 x 256
        // premultiplied raw surface is its own value, so a mix or row sum the
        // device fused, reordered or summed in other precision would round
        // some of them differently from the CPU bloom, the oracle.
        use crate::bloom::Bloom;
        use fmn_frame::half::f16_from_f32;

        if !MetalRenderer::is_available() {
            return;
        }
        let (width, height) = (256_u32, 256_u32);
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut unit = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 40) as f32 / (1_u64 << 24) as f32
        };
        let mut raw = FrameBuffer::new(
            FrameLayout::tight(PixelFormat::Rgba16F, width, height).expect("layout"),
        );
        for pixel in raw.as_bytes_mut().as_chunks_mut::<8>().0 {
            let alpha = unit();
            let channels = [alpha * unit(), alpha * unit(), alpha * unit(), alpha];
            for (bytes, value) in pixel.as_chunks_mut::<2>().0.iter_mut().zip(channels) {
                *bytes = f16_from_f32(value).to_le_bytes();
            }
        }
        let words: Vec<u32> = raw
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
            .collect();
        let mut renderer = MetalRenderer::new().expect("Metal renderer");
        // In bands of every height: the default, one row, a few rows across
        // a radius, more than half the frame. The CPU bloom runs in its
        // default bands, so the bits must not depend on the band height.
        let cases = [
            (0.15, 3.0, BLOOM_BAND_ROWS),
            (0.6, 1.0, BLOOM_BAND_ROWS),
            (0.35, 0.7, BLOOM_BAND_ROWS),
            (0.15, 3.0, 1),
            (0.15, 3.0, 7),
            (0.6, 1.0, 100),
        ];
        for (strength, sigma, band) in cases {
            let bloom = Bloom::new(strength, sigma).expect("bloom");
            renderer.bloom_band_rows = band;
            renderer.raw_surface = Some(SurfaceSlot {
                bytes: raw.as_bytes().len(),
                buffer: renderer.gateway.buffer_u32(&words).expect("surface"),
            });
            renderer
                .bloom_raw_surface(width, height, &bloom)
                .expect("device bloom");
            let ring = (band as usize + 2 * bloom.radius()).min(height as usize);
            assert_eq!(renderer.bloom_scratch_bytes(), width as usize * ring * 16);
            let mut ours = raw.clone();
            renderer
                .raw_surface
                .as_ref()
                .expect("surface")
                .buffer
                .read_u8(ours.as_bytes_mut())
                .expect("read back");
            let mut expected = raw.clone();
            bloom.apply(&mut expected, 4).expect("blooms");
            assert_ne!(expected.as_bytes(), raw.as_bytes(), "{strength}: it blooms");
            assert_eq!(ours.as_bytes(), expected.as_bytes(), "{strength} {band}");
        }
    }

    #[test]
    fn three_d_packet_keeps_prepared_triangles_and_stable_painter_bins() {
        let black = Srgb::from_rgb8(0, 0, 0).to_linear(1.0);
        let white = Srgb::from_rgb8(255, 255, 255).to_linear(0.8);
        let camera = Camera::new(CameraConfig {
            resolution: (64, 48),
            samples: 2,
            background: black,
            ..CameraConfig::default()
        })
        .expect("camera");
        let mesh = SurfaceMesh::new(
            vec![
                SurfaceVertex::colored([-2.0, -1.0, 0.0], [0.0, 0.0, 1.0], white),
                SurfaceVertex::colored([2.0, -1.0, 0.0], [0.0, 0.0, 1.0], white),
                SurfaceVertex::colored([0.0, 1.5, 0.0], [0.0, 0.0, 1.0], white),
            ],
            vec![0, 1, 2],
        )
        .expect("surface");
        let draws = [
            ThreeDDraw::Surface(SurfaceDraw::new(&mesh)),
            ThreeDDraw::TrueDot(TrueDotDraw::glow([-0.5, 0.0, 1.0], 0.7, white)),
            ThreeDDraw::TrueDot(TrueDotDraw::new([0.5, 0.0, 1.2], 0.4, white)),
        ];
        let job = ThreeDJob::new(
            &camera,
            &draws,
            crate::bin::Tiling {
                macro_tile: 32,
                fine_tile: 8,
            },
        )
        .expect("prepared 3D job");
        let flat = FlatThreeDFrame::derive(&job).expect("Metal packet");

        assert_eq!(flat.params_u32, [64, 48, 8, 8, 2, 3]);
        assert_eq!(
            flat.triangles.len() / THREE_D_TRIANGLE_STRIDE,
            5,
            "one surface triangle plus two billboard triangles per dot"
        );
        assert_eq!(
            flat.draw_u32
                .as_chunks::<THREE_D_DRAW_U32_STRIDE>()
                .0
                .iter()
                .map(|draw| draw[2])
                .collect::<Vec<_>>(),
            [
                THREE_D_SHADER_GOURAUD,
                THREE_D_SHADER_DOT,
                THREE_D_SHADER_DOT
            ]
        );
        assert!(
            flat.tile_offsets.windows(2).all(|range| {
                flat.tile_draws[range[0] as usize..range[1] as usize]
                    .windows(2)
                    .all(|pair| pair[0] <= pair[1])
            }),
            "stable scatter must never invert painter order"
        );
        assert!(flat.upload_bytes(false).expect("bounded packet") > 0);
    }

    #[test]
    fn backend_identity_excludes_measurement_noise() {
        let base = MetalReport {
            identity: EngineIdentity::metal(),
            device: "fixture".to_owned(),
            unified_memory: true,
            math_mode: "safe",
            kernel_digest: sha256(b"kernel"),
            transfer_table_digest: sha256(b"transfer table"),
            threads_per_threadgroup: 256,
            max_threads_per_threadgroup: 1024,
            thread_execution_width: 32,
            upload_bytes: 10,
            readback_bytes: 20,
            raw_surface_reused: false,
            output_surface_reused: false,
            elapsed: Duration::from_millis(2),
            prepare: None,
            device_seconds: None,
            output_format: PixelFormat::Rgba8,
            color_range: None,
            chroma_siting: None,
        };
        let mut observed = base.clone();
        observed.upload_bytes = 999;
        observed.elapsed = Duration::from_secs(3);
        observed.prepare = Some(Duration::from_secs(1));
        observed.device_seconds = Some(0.5);
        observed.raw_surface_reused = true;
        assert_eq!(base.backend_digest(), observed.backend_digest());
        observed.device.push_str("-other");
        assert_ne!(base.backend_digest(), observed.backend_digest());
        let mut yuv = base.clone();
        yuv.output_format = PixelFormat::Nv12;
        yuv.color_range = Some(ColorRange::Limited);
        yuv.chroma_siting = Some(ChromaSiting::Left);
        assert_ne!(base.backend_digest(), yuv.backend_digest());
    }

    #[test]
    fn native_preview_validates_dimensions_before_platform_probe() {
        let error =
            NativePreviewRenderer::new(0, 16, "invalid").expect_err("zero width is rejected");
        assert!(matches!(
            error,
            NativePreviewError::Presentation(PresentationError::InvalidDimensions {
                width: 0,
                height: 16
            })
        ));
    }

    #[test]
    fn packed_transfer_table_is_the_authoritative_reel_table() {
        let (words, digest) = build_transfer_table();
        assert_eq!(words.len(), TRANSFER_TABLE_WORDS);
        let tables = fmn_frame::transfer::tables();
        let unpack = |plane: usize, bits: u16| {
            let index = bits as usize;
            let word = words[plane * TRANSFER_TABLE_WORDS_PER_PLANE + index / 4];
            ((word >> ((index % 4) * 8)) & 0xff) as u8
        };
        for bits in [0, 1, 0x3555, 0x3c00, 0x7c00, 0x7e00, u16::MAX] {
            assert_eq!(unpack(0, bits), tables.srgb8_from_f16(bits));
            assert_eq!(unpack(1, bits), tables.linear8_from_f16(bits));
        }
        let rebuilt_bytes = words
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect::<Vec<_>>();
        assert_eq!(digest, sha256(&rebuilt_bytes));
    }

    #[test]
    fn preview_fallback_is_reserved_for_backend_failures() {
        assert!(
            MetalError::IncompleteDispatch {
                kernel: RASTER_KERNEL,
                completed: 0,
                expected: 1,
            }
            .permits_preview_fallback()
        );
        assert!(
            MetalError::ThreadgroupTooLarge {
                kernel: RASTER_KERNEL,
                requested: 256,
                maximum: 128,
            }
            .permits_preview_fallback()
        );
        assert!(!MetalError::SizeOverflow("fixture").permits_preview_fallback());
        assert!(
            !MetalError::UnsupportedThreeDPrimitive {
                draw: 0,
                primitive: "fixture",
            }
            .permits_preview_fallback(),
            "frame-local capability gaps must not demote a healthy device"
        );
        assert_eq!(
            NativePreviewError::Presentation(PresentationError::Unavailable).stream_fallback(),
            Some(PreviewFallback::Unavailable)
        );
        assert!(matches!(
            NativePreviewError::Presentation(PresentationError::WrongThread).stream_fallback(),
            Some(PreviewFallback::BackendFailure(_))
        ));
        assert!(
            NativePreviewError::Presentation(PresentationError::InvalidDimensions {
                width: 0,
                height: 1,
            })
            .stream_fallback()
            .is_none(),
            "caller layout errors must not be mislabeled as backend fallback"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unsupported_three_d_packet_falls_back_without_demoting_metal() {
        use crate::three_d::VectorDraw;
        use fmn_mobject::{Mobject, RecordBuffer, RecordSchema, Stage};

        if !MetalRenderer::is_available() {
            return;
        }
        let camera = Camera::new(CameraConfig {
            resolution: (16, 16),
            samples: 1,
            background: Srgb::from_rgb8(0, 0, 0).to_linear(1.0),
            ..CameraConfig::default()
        })
        .expect("camera");
        // A closed square of quadratic segments, as the retained IR stores
        // a path: the one 3D primitive the Metal route does not map.
        let corners = [
            [-1.0_f64, -1.0, 0.0],
            [1.0, -1.0, 0.0],
            [1.0, 1.0, 0.0],
            [-1.0, 1.0, 0.0],
        ];
        let mut points = vec![corners[0]];
        for index in 1..=corners.len() {
            let next = corners[index % corners.len()];
            let previous = points[points.len() - 1];
            points.push([
                0.5 * (previous[0] + next[0]),
                0.5 * (previous[1] + next[1]),
                0.5 * (previous[2] + next[2]),
            ]);
            points.push(next);
        }
        let mut buffer =
            RecordBuffer::new(RecordSchema::vmobject(), points.len()).expect("records");
        for (index, point) in points.iter().enumerate() {
            buffer.write(
                index,
                "point",
                &[point[0] as f32, point[1] as f32, point[2] as f32],
            );
            buffer.write(index, "fill_rgba", &[0.2, 0.4, 0.6, 1.0]);
            buffer.write(index, "stroke_rgba", &[0.9, 0.3, 0.1, 1.0]);
            buffer.write(index, "stroke_width", &[2.0]);
            buffer.write(index, "fill_border_width", &[0.0]);
        }
        let mut stage = Stage::new();
        let square = stage.add(Mobject::from_buffer(buffer));
        stage.add_to_scene(square).expect("rooted");
        let mut plan = RenderPlan::new();
        plan.sync(&stage, camera.revision()).expect("vector plan");
        let draws = [ThreeDDraw::Vector(VectorDraw::new(&plan, 0))];
        let job = ThreeDJob::new(&camera, &draws, crate::bin::Tiling::default()).expect("job");
        let expected = render_cpu_three_d_rgba8(&job, 1).expect("CPU frame");
        let mut renderer = PreviewRenderer::new().expect("Metal preview renderer");
        let preview = renderer
            .render_three_d(&job, 1)
            .expect("an unsupported vector uses CPU for this frame");

        assert!(matches!(
            preview.route,
            PreviewRoute::FastCpu(PreviewFallback::Unsupported(_))
        ));
        assert_eq!(preview.frame.as_bytes(), expected.as_bytes());
        assert!(
            matches!(renderer, PreviewRenderer::Metal(_)),
            "a frame-local capability gap must not demote the device"
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn yuv_output_validation_refuses_semantic_mismatches_before_dispatch() {
        let config = FrameConfig::new(
            Viewport {
                width: 16,
                height: 16,
            },
            ScreenMap {
                scale: 1.0,
                origin: [8.0, 8.0],
                y_up: false,
            },
            LinearRgba {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            },
        );
        let p010 = FrameLayout::tight(PixelFormat::P010, 16, 16).expect("valid P010 layout");
        assert!(matches!(
            validate_yuv_output(&p010, config, PixelFormat::P010, ColorRange::Full),
            Err(MetalError::Frame(FrameError::UnsupportedConversion(
                "P010 output is limited-range only"
            )))
        ));

        let rgba = FrameLayout::tight(PixelFormat::Rgba8, 16, 16).expect("valid RGBA layout");
        assert!(matches!(
            validate_yuv_output(&rgba, config, PixelFormat::Nv12, ColorRange::Limited),
            Err(MetalError::Frame(FrameError::FormatMismatch {
                expected: "Nv12 destination",
                got: PixelFormat::Rgba8,
            }))
        ));

        let other_size = FrameLayout::tight(PixelFormat::Nv12, 18, 16).expect("valid NV12 layout");
        assert!(matches!(
            validate_yuv_output(&other_size, config, PixelFormat::Nv12, ColorRange::Limited,),
            Err(MetalError::Frame(FrameError::DimensionMismatch))
        ));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn unavailable_metal_renders_through_the_truthful_cpu_preview_route() {
        let mut renderer = PreviewRenderer::new().expect("unavailability is a supported state");
        assert!(matches!(
            renderer,
            PreviewRenderer::FastCpu(PreviewFallback::Unavailable)
        ));

        let stage = Stage::new();
        let config = FrameConfig::new(
            Viewport {
                width: 16,
                height: 16,
            },
            ScreenMap {
                scale: 1.0,
                origin: [8.0, 8.0],
                y_up: false,
            },
            LinearRgba {
                r: 0.04,
                g: 0.05,
                b: 0.06,
                a: 1.0,
            },
        );
        let mut plan = RenderPlan::new();
        plan.sync(&stage, 0).expect("valid Metal fixture");
        let mono = MonoTable::build(&plan, config.map).expect("bounded Metal monotone table");
        let binning = Binning::build(&plan, config.viewport, Tiling::default(), config.map)
            .expect("bounded test binning");
        let expected =
            render_cpu_rgba8(&plan, &mono, &binning, config, 1).expect("CPU comparison frame");
        let preview = renderer
            .render(&plan, &mono, &binning, config, 1)
            .expect("CPU fallback renders a preview frame");

        assert_eq!(
            preview.route,
            PreviewRoute::FastCpu(PreviewFallback::Unavailable)
        );
        assert_eq!(preview.identity(), EngineIdentity::fast());
        assert!(preview.metal.is_none());
        assert_eq!(preview.frame.as_bytes(), expected.as_bytes());

        let camera = Camera::new(CameraConfig {
            resolution: (16, 16),
            samples: 1,
            background: config.background,
            ..CameraConfig::default()
        })
        .expect("3D camera");
        let dot = TrueDotDraw::glow(
            [0.0, 0.0, 0.0],
            0.5,
            Srgb::from_rgb8(255, 128, 32).to_linear(0.8),
        );
        let draws = [ThreeDDraw::TrueDot(dot)];
        let job = ThreeDJob::new(&camera, &draws, Tiling::default()).expect("3D job");
        let expected = render_cpu_three_d_rgba8(&job, 1).expect("3D CPU comparison frame");
        let preview = renderer
            .render_three_d(&job, 1)
            .expect("CPU fallback renders a 3D preview frame");
        assert_eq!(
            preview.route,
            PreviewRoute::FastCpu(PreviewFallback::Unavailable)
        );
        assert_eq!(preview.frame.as_bytes(), expected.as_bytes());
    }
}
