//! Owned Lumen jobs between the serial scene owner and the existing runtime.

mod adaptive;
pub use adaptive::{NativeAdaptiveCamera, NativeAdaptiveRoutes};
pub use fmn_render::{PlanarCapturePolicy, planar_stage_refusal};

use std::cell::RefCell;
use std::fmt;
use std::sync::{Arc, Mutex, Weak};

use fmn_anim::pure_frame::PureFrameJob;
use fmn_frame::convert::{
    YuvConversionTeam, rgba16f_to_bgra8, rgba16f_to_nv12_threaded, rgba16f_to_p010_hdr_pq_threaded,
    rgba16f_to_p010_threaded, rgba16f_to_rgba8,
};
use fmn_frame::{
    ChromaSiting, ColorRange, FrameBuffer, FrameError, FrameLayout, HdrPqConfig, PixelFormat,
    VideoColorGrade,
};
use fmn_mobject::FrozenRenderState;
use fmn_output::{EmitterError, EmitterHandle, FrameReservation};
use fmn_render::{
    Camera, CameraConfig, EngineIdentity, FrameArena, OwnedVectorFrame, PixelTileCache,
    PreparedCameraFrame, RasterTeam, RetainedFrameRenderer, RetainedFrameRendererConfig,
    RetainedFrameRendererError, VectorFrameCompiler, Viewport,
};
use fmn_runtime::{
    ExecutionEngine, ExecutionPlan, FrameStream, FrameStreamError, OutputPixelFormat,
    PipelineStages, PipelineStats, TeamPlan, TeamRole,
};

use fmn_scene::timeline_bundle::{BundleReadError, TimelineFrameCache, TimelineFrameJob};

use super::RenderError;

/// Worker lifetime policy for native NV12 and P010 output conversion.
///
/// Both policies produce the same bytes and use the execution plan's render
/// team widths. RGBA and BGRA output are unaffected. Persistent teams avoid
/// per-frame worker creation, but publish their private bands with an extra
/// output-frame copy; they are not assumed to improve throughput.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum YuvConversionPolicy {
    /// Borrow the raw raster and convert directly into the reserved output
    /// slot, creating scoped workers for each sufficiently large frame.
    #[default]
    Scoped,
    /// Retain conversion workers and their bounded bands for the render
    /// stream. One-thread and small-frame conversions remain inline.
    Persistent,
}

impl YuvConversionPolicy {
    /// Additional pixel storage to admit for one render team.
    ///
    /// Add this allowance for every team in the execution plan, alongside
    /// raster/cache storage and ordinary worker/container overhead. A native
    /// stream fixes output geometry and format, so the bands never grow beyond
    /// this bound. Scoped, non-YUV, and inline conversion require no bands.
    #[must_use]
    pub fn scratch_bytes(self, layout: &FrameLayout, threads: usize) -> usize {
        match self {
            Self::Scoped => 0,
            Self::Persistent => YuvConversionTeam::scratch_bytes(layout, threads),
        }
    }
}

thread_local! {
    // Created and dropped on the runtime's scoped render worker. No live
    // arena, callable or RNG crosses a thread boundary. At most one decoded
    // pure endpoint pair is retained, and recorded frames release that pair.
    static COMPILED_ENDPOINTS: RefCell<TimelineFrameCache> = RefCell::default();
}

/// A failure in worker-owned preparation, rasterization, conversion, or publication.
#[derive(Debug)]
pub enum NativeFrameError {
    /// A validated compiled frame refused reconstruction on its worker.
    Bundle(BundleReadError),
    /// A prepared animation could not evaluate its exact native sample.
    Animation(fmn_anim::AnimError),
    /// Lumen refused the frozen input.
    Renderer(RetainedFrameRendererError),
    /// A frozen camera/light capture was invalid.
    Camera(fmn_render::CameraError),
    /// A camera rig could not be sampled from its reconstructed frame.
    CameraRig(fmn_scene::SceneError),
    /// Frame layout or output conversion failed.
    Frame(FrameError),
    /// The ordered output stream failed or was cancelled.
    Emitter(EmitterError),
    /// A worker's retained scratch could not be used safely.
    WorkerState(&'static str),
}

impl fmt::Display for NativeFrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bundle(error) => error.fmt(f),
            Self::Animation(error) => error.fmt(f),
            Self::Renderer(error) => error.fmt(f),
            Self::Camera(error) => error.fmt(f),
            Self::CameraRig(error) => error.fmt(f),
            Self::Frame(error) => error.fmt(f),
            Self::Emitter(error) => error.fmt(f),
            Self::WorkerState(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for NativeFrameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Bundle(error) => Some(error),
            Self::Animation(error) => Some(error),
            Self::Renderer(error) => Some(error),
            Self::Camera(error) => Some(error),
            Self::CameraRig(error) => Some(error),
            Self::Frame(error) => Some(error),
            Self::Emitter(error) => Some(error),
            Self::WorkerState(_) => None,
        }
    }
}

pub(super) enum NativeFrame {
    Camera(Arc<PreparedCameraFrame>),
    Vector(OwnedVectorFrame),
    Compiled {
        job: TimelineFrameJob,
        config: RetainedFrameRendererConfig,
        camera: Option<Camera>,
    },
    Pure {
        job: PureFrameJob,
        config: RetainedFrameRendererConfig,
        camera: Option<Camera>,
    },
    RigPure {
        job: PureFrameJob,
        config: RetainedFrameRendererConfig,
        rig: fmn_scene::CameraRig,
        base: CameraConfig,
    },
    AdaptivePure {
        job: PureFrameJob,
        config: RetainedFrameRendererConfig,
        camera: NativeAdaptiveCamera,
    },
}

/// Captured data is callback-free; compilation stays on the ordered prepare worker.
#[allow(
    clippy::large_enum_variant,
    reason = "bounded frame inputs move once; boxing would allocate per captured frame"
)]
pub(super) enum NativeFrameInput {
    Frozen {
        state: FrozenRenderState,
        camera: Option<Camera>,
    },
    Ready(NativeFrame),
}

pub(super) struct NativeFrameJob {
    pub frame: NativeFrameInput,
    // Reserve on the scene owner, in capture order, not on raster workers.
    pub output: FrameReservation,
}

pub(super) struct PreparedFrameJob {
    frame: NativeFrame,
    output: FrameReservation,
}

// Lumen already retains the latest complete immutable capture. Share one
// handle to that same capture so workers can hold weak pixel identities
// without extending a previous scene's lifetime beyond its in-flight permits.
struct CameraCompiler {
    renderer: RetainedFrameRenderer,
    latest: Option<Arc<PreparedCameraFrame>>,
}

impl CameraCompiler {
    #[cfg(test)]
    fn new(config: RetainedFrameRendererConfig) -> Result<Self, RetainedFrameRendererError> {
        Self::with_projection_cache_budget(config, 0)
    }

    fn with_projection_cache_budget(
        config: RetainedFrameRendererConfig,
        max_projection_bytes: usize,
    ) -> Result<Self, RetainedFrameRendererError> {
        let mut renderer = RetainedFrameRenderer::new(config)?;
        renderer.set_camera_projection_cache_budget_bytes(max_projection_bytes);
        Ok(Self {
            renderer,
            latest: None,
        })
    }

    fn prepare_with_camera(
        &mut self,
        stage: &fmn_mobject::Stage,
        camera: &Camera,
    ) -> Result<Arc<PreparedCameraFrame>, RetainedFrameRendererError> {
        let prepared = match self.renderer.prepare_with_camera(stage, camera) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.latest = None;
                return Err(error);
            }
        };
        if let Some(latest) = &self.latest
            && latest.same_capture(&prepared)
        {
            return Ok(Arc::clone(latest));
        }
        let prepared = Arc::new(prepared);
        self.latest = Some(Arc::clone(&prepared));
        Ok(prepared)
    }
}

/// Tile decisions actually taken across a completed native CPU render.
/// A whole camera-raster hit bypasses tile planning and is counted separately.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NativeTileStats {
    /// Eligible tiles whose rasterization was skipped.
    pub hits: u64,
    /// Eligible tiles that needed rasterization.
    pub misses: u64,
    /// Tiles that could not be retained.
    pub poisoned: u64,
    /// Tiles that contained no commands.
    pub empty: u64,
    /// Camera frames served directly from an intact raw raster.
    pub reused_camera_frames: u64,
}

impl NativeTileStats {
    fn record(&mut self, stats: fmn_render::CacheStats) {
        self.merge(Self {
            hits: stats.hits as u64,
            misses: stats.misses as u64,
            poisoned: stats.poisoned as u64,
            empty: stats.empty as u64,
            reused_camera_frames: 0,
        });
    }

    fn merge(&mut self, other: Self) {
        self.hits = self.hits.saturating_add(other.hits);
        self.misses = self.misses.saturating_add(other.misses);
        self.poisoned = self.poisoned.saturating_add(other.poisoned);
        self.empty = self.empty.saturating_add(other.empty);
        self.reused_camera_frames = self
            .reused_camera_frames
            .saturating_add(other.reused_camera_frames);
    }
}

#[derive(Default)]
struct RenderWorker {
    tile_stats: NativeTileStats,
    arena: FrameArena,
    cache: PixelTileCache,
    // Keep raster workers alive for the entire render stream. Each team owns
    // disjoint reusable bands; only immutable frame inputs cross to them.
    raster_team: Option<RasterTeam>,
    yuv_conversion: YuvConversionPolicy,
    hdr_pq: Option<HdrPqConfig>,
    conversion_team: Option<YuvConversionTeam>,
    compiled_vector: Option<VectorFrameCompiler>,
    compiled_camera: Option<CameraCompiler>,
    // One raw surface shared by camera and vector frames. Only a vector
    // raster carries the cache token proving its cached pixels remain intact.
    // Switching routes must clear that token, without retaining a second frame.
    spare: Option<(FrameBuffer, Option<u64>)>,
    // Identifies only the successful camera raster in `spare`. Weak ownership
    // keeps neither geometry nor expired frame permits alive between jobs.
    camera_pixels: Weak<PreparedCameraFrame>,
}

// Bound an explicitly admitted camera cache to at most one raw surface.
// Camera compilers own separate preparation frames; this optional allowance
// must therefore be reserved in addition to their mandatory resident storage.
pub(super) fn camera_cache_budget_bytes(viewport: Viewport) -> usize {
    let surface = u64::from(viewport.width)
        .saturating_mul(u64::from(viewport.height))
        .saturating_mul(8);
    usize::try_from(surface)
        .unwrap_or(usize::MAX)
        .min(PixelTileCache::DEFAULT_KEY_BUDGET_BYTES)
}

impl RenderWorker {
    fn with_cache_budgets(max_prefix_bytes: usize, max_camera_bytes: usize) -> Self {
        let mut cache = PixelTileCache::with_budgets(
            PixelTileCache::DEFAULT_KEY_BUDGET_BYTES,
            max_prefix_bytes,
        );
        cache.set_camera_budget_bytes(max_camera_bytes);
        Self {
            cache,
            ..Self::default()
        }
    }

    // Render into the recycled raster, convert into the output slot on the
    // same team, then keep the raster for the next frame. A raster from a
    // failed render is dropped, so a stale surface can never be resumed.
    fn render_vector(
        &mut self,
        frame: &OwnedVectorFrame,
        threads: usize,
        output: &mut FrameBuffer,
    ) -> Result<(), NativeFrameError> {
        if threads == 0 {
            return Err(NativeFrameError::Renderer(
                RetainedFrameRendererError::InvalidThreads,
            ));
        }
        self.camera_pixels = Weak::new();
        let layout = frame.raster_layout().map_err(NativeFrameError::Frame)?;
        let (mut raster, resume) = match self.spare.take() {
            Some((raster, serial)) if *raster.layout() == layout => (raster, serial),
            _ => (FrameBuffer::new(layout), None),
        };
        if self
            .raster_team
            .as_ref()
            .is_none_or(|team| team.threads() != fmn_render::effective_threads(threads))
        {
            self.raster_team = Some(RasterTeam::new(threads).map_err(NativeFrameError::Renderer)?);
        }
        let team = self
            .raster_team
            .as_mut()
            .ok_or(NativeFrameError::WorkerState(
                "missing persistent raster team",
            ))?;
        let stats = frame
            .render_cached_into_with_team(
                team,
                &mut self.arena,
                &mut self.cache,
                &mut raster,
                resume,
            )
            .map_err(NativeFrameError::Renderer)?;
        let raster = self.convert(raster, output, threads)?;
        self.tile_stats.record(stats.cache);
        self.spare = Some((raster, Some(self.cache.serial())));
        Ok(())
    }

    // Return whether an intact raster was reused. Conversion and publication
    // still run for every frame; only the redundant Lumen raster is omitted.
    fn render_camera(
        &mut self,
        frame: &Arc<PreparedCameraFrame>,
        threads: usize,
        output: &mut FrameBuffer,
    ) -> Result<bool, NativeFrameError> {
        if threads == 0 {
            return Err(NativeFrameError::Renderer(
                RetainedFrameRendererError::InvalidThreads,
            ));
        }
        let layout = frame.layout().map_err(NativeFrameError::Frame)?;
        let same_capture = self
            .camera_pixels
            .upgrade()
            .is_some_and(|previous| Arc::ptr_eq(&previous, frame));
        // Clear before any fallible write, including output conversion on a
        // cache hit. Success alone publishes the new raster and its identity.
        self.camera_pixels = Weak::new();
        let (mut raster, reused) = match self.spare.take() {
            Some((raster, serial)) if *raster.layout() == layout => {
                (raster, same_capture && serial.is_none())
            }
            _ => (FrameBuffer::new(layout), false),
        };
        let stats = if reused {
            None
        } else {
            if self
                .raster_team
                .as_ref()
                .is_none_or(|team| team.threads() != fmn_render::effective_threads(threads))
            {
                self.raster_team =
                    Some(RasterTeam::new(threads).map_err(NativeFrameError::Renderer)?);
            }
            Some(
                frame
                    .render_cached_into_with_team(
                        self.raster_team
                            .as_mut()
                            .ok_or(NativeFrameError::WorkerState(
                                "missing persistent camera raster team",
                            ))?,
                        &mut self.cache,
                        &mut raster,
                    )
                    .map_err(NativeFrameError::Renderer)?
                    .cache,
            )
        };
        let raster = self.convert(raster, output, threads)?;
        if let Some(stats) = stats {
            self.tile_stats.record(stats);
        } else {
            self.tile_stats.reused_camera_frames =
                self.tile_stats.reused_camera_frames.saturating_add(1);
        }
        self.spare = Some((raster, None));
        self.camera_pixels = Arc::downgrade(frame);
        Ok(reused)
    }

    // Conversion takes ownership of the recycled raster. Only successful
    // completion returns it to the cache; a failed conversion cannot publish
    // either a stale resume token or a camera-pixel identity.
    fn convert(
        &mut self,
        raster: FrameBuffer,
        output: &mut FrameBuffer,
        threads: usize,
    ) -> Result<FrameBuffer, NativeFrameError> {
        if let Some(profile) = self.hdr_pq {
            rgba16f_to_p010_hdr_pq_threaded(
                &raster,
                output,
                ColorRange::Limited,
                ChromaSiting::Left,
                profile,
                threads,
            )
            .map_err(NativeFrameError::Frame)?;
            return Ok(raster);
        }
        if self.yuv_conversion == YuvConversionPolicy::Persistent
            && matches!(
                output.layout().format(),
                PixelFormat::Nv12 | PixelFormat::P010
            )
        {
            if self
                .conversion_team
                .as_ref()
                .is_none_or(|team| team.threads() != fmn_render::effective_threads(threads))
            {
                self.conversion_team =
                    Some(YuvConversionTeam::new(threads).map_err(NativeFrameError::Frame)?);
            }
            self.conversion_team
                .as_mut()
                .ok_or(NativeFrameError::WorkerState(
                    "missing persistent YUV conversion team",
                ))?
                .convert(raster, output, ColorRange::Limited, ChromaSiting::Left)
                .map_err(NativeFrameError::Frame)
        } else {
            convert_into(&raster, output, threads)?;
            Ok(raster)
        }
    }
}

pub(super) struct NativeFrameStages {
    // FrameStream invokes prepare in source order on its single preparation
    // worker. The mutex satisfies PipelineStages' shared-reference contract;
    // raster teams never acquire it. Only one retained compiler is allocated.
    compiler: Mutex<NativeCompiler>,
    // One independent arena/cache per real render team. No global raster lock:
    // nonconsecutive frame contents and cache identities decide reuse.
    workers: Arc<[Mutex<RenderWorker>]>,
    // The preparation compiler and each optional compiled-camera worker own
    // distinct projection caches; frozen packets share their compiler's cache.
    max_projection_bytes_per_compiler: usize,
    color_grade: VideoColorGrade,
}

impl NativeFrameStages {
    fn new(
        render_teams: usize,
        compiler: NativeCompiler,
        max_prefix_bytes_per_team: usize,
        max_camera_bytes_per_team: usize,
        max_projection_bytes_per_compiler: usize,
        yuv_conversion: YuvConversionPolicy,
    ) -> Self {
        Self {
            compiler: Mutex::new(compiler),
            max_projection_bytes_per_compiler,
            color_grade: VideoColorGrade::default(),
            workers: (0..render_teams)
                .map(|_| {
                    let mut worker = RenderWorker::with_cache_budgets(
                        max_prefix_bytes_per_team,
                        max_camera_bytes_per_team,
                    );
                    worker.yuv_conversion = yuv_conversion;
                    Mutex::new(worker)
                })
                .collect(),
        }
    }
}

impl NativeFrameStages {
    fn rasterize_reconstructed(
        &self,
        stage: &fmn_mobject::Stage,
        config: RetainedFrameRendererConfig,
        camera: Option<Camera>,
        team: &TeamPlan,
        output: &mut FrameReservation,
    ) -> Result<(), NativeFrameError> {
        let TeamRole::Render(index) = team.role else {
            return Err(NativeFrameError::WorkerState(
                "compiled frame requires a render team",
            ));
        };
        let mut worker = self
            .workers
            .get(index)
            .ok_or(NativeFrameError::WorkerState(
                "compiled frame has no worker state",
            ))?
            .lock()
            .map_err(|_| NativeFrameError::WorkerState("compiled worker state was poisoned"))?;
        // A compiled camera track or adaptive capture can replace the camera
        // admitted at pipeline construction. Validate that effective frame
        // policy before rasterization, while the output reservation is intact.
        if worker.hdr_pq.is_some()
            && camera
                .as_ref()
                .map_or(config.frame.background.a, |camera| camera.background().a)
                != 1.0
        {
            return Err(NativeFrameError::Frame(FrameError::UnsupportedConversion(
                "BT.2020/PQ output requires an opaque background on every frame",
            )));
        }
        if let Some(camera) = camera {
            if worker.compiled_camera.is_none() {
                worker.compiled_camera = Some(
                    CameraCompiler::with_projection_cache_budget(
                        config,
                        self.max_projection_bytes_per_compiler,
                    )
                    .map_err(NativeFrameError::Renderer)?,
                );
            }
            let compiler = worker
                .compiled_camera
                .as_mut()
                .ok_or(NativeFrameError::WorkerState(
                    "missing compiled camera renderer",
                ))?;
            // A retained worker can receive different adaptive camera policies
            // on successive jobs. Apply the effective tiles before checking
            // projection/pixel reuse, including a return to the default policy.
            compiler.renderer.set_camera_tiling(config.tiling);
            let frame = compiler
                .prepare_with_camera(stage, &camera)
                .map_err(NativeFrameError::Renderer)?;
            worker.render_camera(&frame, team.threads(), output.frame_mut())?;
        } else {
            if worker.compiled_vector.is_none() {
                worker.compiled_vector =
                    Some(VectorFrameCompiler::new(config).map_err(NativeFrameError::Renderer)?);
            }
            let frame = worker
                .compiled_vector
                .as_mut()
                .ok_or(NativeFrameError::WorkerState(
                    "missing compiled vector compiler",
                ))?
                .capture(stage, 0)
                .map_err(NativeFrameError::Renderer)?;
            worker.render_vector(&frame, team.threads(), output.frame_mut())?;
        }
        Ok(())
    }
}

impl PipelineStages for NativeFrameStages {
    type Frame = NativeFrameJob;
    type Prepared = PreparedFrameJob;
    // Converted on the render team that rasterized it (see `convert`).
    type Rasterized = FrameReservation;
    type Output = FrameReservation;
    type Error = NativeFrameError;

    fn prepare(&self, job: NativeFrameJob, _: &TeamPlan) -> Result<PreparedFrameJob, Self::Error> {
        let NativeFrameJob { frame, output } = job;
        let frame = match frame {
            NativeFrameInput::Ready(frame) => frame,
            NativeFrameInput::Frozen { state, camera } => {
                // Materialization moves the frozen buffers and graph vectors.
                // It installs no callbacks and drops no owner-thread updaters.
                let stage = state.materialize();
                let mut compiler = self.compiler.lock().map_err(|_| {
                    NativeFrameError::WorkerState("frame preparation compiler was poisoned")
                })?;
                match (&mut *compiler, camera.as_ref()) {
                    (NativeCompiler::Vector(compiler), None) => NativeFrame::Vector(
                        compiler
                            .capture(&stage, 0)
                            .map_err(NativeFrameError::Renderer)?,
                    ),
                    (NativeCompiler::Camera(renderer), Some(camera)) => NativeFrame::Camera(
                        renderer
                            .prepare_with_camera(&stage, camera)
                            .map_err(NativeFrameError::Renderer)?,
                    ),
                    _ => {
                        return Err(NativeFrameError::WorkerState(
                            "frozen camera policy does not match the retained compiler",
                        ));
                    }
                }
            }
        };
        Ok(PreparedFrameJob { frame, output })
    }

    fn rasterize(
        &self,
        job: PreparedFrameJob,
        team: &TeamPlan,
    ) -> Result<Self::Rasterized, Self::Error> {
        let PreparedFrameJob { frame, mut output } = job;
        match frame {
            NativeFrame::Camera(frame) => {
                let TeamRole::Render(index) = team.role else {
                    return Err(NativeFrameError::WorkerState(
                        "rasterization requires a render team",
                    ));
                };
                let worker = self
                    .workers
                    .get(index)
                    .ok_or(NativeFrameError::WorkerState(
                        "render team has no retained worker state",
                    ))?;
                let mut worker = worker.lock().map_err(|_| {
                    NativeFrameError::WorkerState(
                        "render worker scratch was poisoned by an earlier panic",
                    )
                })?;
                worker.render_camera(&frame, team.threads(), output.frame_mut())?;
            }
            NativeFrame::Compiled {
                job,
                config,
                camera,
            } => {
                // Reconstruction is inside the render-team worker, not the
                // serial source or prepare stage. It returns a local Stage
                // which is compiled here and dropped before conversion.
                let (stage, recorded_camera) = COMPILED_ENDPOINTS
                    .with(|cache| {
                        cache.borrow_mut().materialize_with_camera(
                            &job,
                            (config.frame.viewport.width, config.frame.viewport.height),
                        )
                    })
                    .map_err(NativeFrameError::Bundle)?;
                let camera = recorded_camera.or(camera);
                self.rasterize_reconstructed(&stage, config, camera, team, &mut output)?;
            }
            NativeFrame::Pure {
                job,
                config,
                camera,
            } => {
                // Only a closed prepared native program crosses here. Its
                // per-frame animation and arena are created on this render
                // team, not on the ordered preparation worker or scene owner.
                let stage = job.try_materialize().map_err(NativeFrameError::Animation)?;
                self.rasterize_reconstructed(&stage, config, camera, team, &mut output)?;
            }
            NativeFrame::RigPure {
                job,
                config,
                rig,
                base,
            } => {
                // Camera trackers and geometry are evaluated by the same
                // closed program at the same nominal sample. Sampling the
                // owner here would freeze the begin pose for every frame.
                let stage = job.try_materialize().map_err(NativeFrameError::Animation)?;
                let camera = Camera::new(
                    rig.sample(&stage, &base)
                        .map_err(NativeFrameError::CameraRig)?,
                )
                .map_err(NativeFrameError::Camera)?;
                self.rasterize_reconstructed(&stage, config, Some(camera), team, &mut output)?;
            }
            NativeFrame::AdaptivePure {
                job,
                mut config,
                camera,
            } => {
                let stage = job.try_materialize().map_err(NativeFrameError::Animation)?;
                let (pose, refusal) = camera.for_stage(&stage)?;
                config.frame.background = camera.background();
                if pose.is_some()
                    && let Some(tiling) = camera.camera_tiling()
                {
                    config.tiling = tiling;
                }
                self.rasterize_reconstructed(&stage, config, pose, team, &mut output)?;
                camera.record(output.sequence(), refusal)?;
            }
            NativeFrame::Vector(frame) => {
                let TeamRole::Render(index) = team.role else {
                    return Err(NativeFrameError::WorkerState(
                        "rasterization requires a render team",
                    ));
                };
                let worker = self
                    .workers
                    .get(index)
                    .ok_or(NativeFrameError::WorkerState(
                        "render team has no retained worker state",
                    ))?;
                let mut worker = worker.lock().map_err(|_| {
                    NativeFrameError::WorkerState(
                        "render worker scratch was poisoned by an earlier panic",
                    )
                })?;
                worker.render_vector(&frame, team.threads(), output.frame_mut())?;
            }
        }
        // Creative movie grading follows the one transfer, while this affine
        // worker still owns the reserved output. Raw caches remain ungraded;
        // independent frame teams also keep this pass off the serial emitter.
        self.color_grade
            .apply(output.frame_mut())
            .map_err(NativeFrameError::Frame)?;
        Ok(output)
    }

    // Output conversion runs at the end of `rasterize`, on the render team's
    // threads, which are otherwise idle until the next frame arrives. The
    // output team has at most two SMT siblings (one E-core on macOS); at 4K
    // the conversion there was the pipeline's serial bottleneck. Same bytes:
    // on a 128-thread Linux host, 600 4K frames took 13.3 s fused vs 13.5 s
    // on the output team.
    fn convert(
        &self,
        output: FrameReservation,
        _: &TeamPlan,
    ) -> Result<FrameReservation, Self::Error> {
        Ok(output)
    }
}

// Direct binary16 kernels: no frame-sized RGBA8 intermediate per frame (PG-6).
// BGRA/NV12 are byte-identical to the legacy two-step route; P010 keeps its
// precision beyond eight bits. The video formats fan out over `threads`: at
// 4K the serial NV12 pass was the largest single cost.
fn convert_into(
    frame: &FrameBuffer,
    destination: &mut FrameBuffer,
    threads: usize,
) -> Result<(), NativeFrameError> {
    match destination.layout().format() {
        PixelFormat::Rgba8 => rgba16f_to_rgba8(frame, destination),
        PixelFormat::Bgra8 => rgba16f_to_bgra8(frame, destination),
        PixelFormat::Nv12 => rgba16f_to_nv12_threaded(
            frame,
            destination,
            ColorRange::Limited,
            ChromaSiting::Left,
            threads,
        ),
        PixelFormat::P010 => rgba16f_to_p010_threaded(
            frame,
            destination,
            ColorRange::Limited,
            ChromaSiting::Left,
            threads,
        ),
        PixelFormat::Rgba16F => {
            return Err(NativeFrameError::WorkerState(
                "RGBA16F is a renderer intermediate, not a native output format",
            ));
        }
    }
    .map_err(NativeFrameError::Frame)
}

/// Shared CPU capture-to-output pipeline for native front doors.
///
/// The caller owns the `OrderedEmitter` and its final artifact publication.
/// The scene owner freezes callback-free data after admission. The existing
/// in-order preparation worker materializes and compiles it while the owner
/// advances the next frame. Raster/conversion work uses every planned render
/// team and their worker-local retained tile caches. Unchanged camera captures
/// also reuse the team's complete raw raster; conversion and output sequence
/// publication still occur for every admitted frame.
/// The output ring capacity must equal `plan.frames_in_flight`.
/// Call `finish` successfully BEFORE finishing the emitter. Dropping an
/// unfinished adapter cancels the emitter before joining all pipeline workers.
///
/// Pixel admission must include one retained RGBA16F cache per affine render
/// team and one RGBA16F band surface per multithreaded vector team, in addition
/// to the plan's in-flight surfaces. Camera compilation retains another raw
/// frame on the preparation worker or each compiled-camera render team. A
/// team that switches routes retains both its vector cache and band surface
/// alongside its camera compiler. Caller-owned serial renderers and their
/// caches require a separate allowance when they coexist with this pipeline.
/// Camera and planar tile payloads replace one another. Camera tile reuse is
/// opt-in through [`Self::with_cache_budgets`]: its admitted key/pixel allowance
/// is additional to camera compiler frames, and exhaustion rasterizes uncached.
/// Projected draw retention has a separate allowance for each camera compiler:
/// the preparation compiler plus at most one fallback compiler per render team.
/// Its shared rows, profiles and metadata are accounted, with separate space
/// needed for bounded publication metadata and allocator overhead. Frozen
/// packets share that cache instead of adding a budget owner.
/// The ordinary constructors disable both extra camera caches.
/// Native-resolution planar workers can also retain bounded static-prefix checkpoints,
/// including adaptive-AA state on the fast CPU route.
/// The default accounted allowance is [`PixelTileCache::DEFAULT_PREFIX_BUDGET_BYTES`]
/// per team, with additional container/allocator overhead. Call
/// [`Self::with_prefix_cache_budget`] to lower or disable that optional storage.
/// Forced-SSAA fast CPU and fixed-camera pipelines disable it.
/// Scoped output conversion runs directly from the RGBA16F raster into the
/// reserved output slot. [`YuvConversionPolicy::Persistent`] additionally
/// retains disjoint YUV bands per render team; callers must admit
/// [`YuvConversionPolicy::scratch_bytes`] for each team's output layout and
/// thread count. Neither route allocates a frame-sized intermediate on each
/// warmed conversion. Frozen graph/record
/// storage is additional to that pixel budget, with at most one input per
/// admitted pipeline slot. Worker camera-pixel identities are weak and retain
/// no additional scene resources. Caller-retained replay packets have their own lifetime.
pub struct NativeFramePipeline {
    workers: Arc<[Mutex<RenderWorker>]>,
    camera: Option<Camera>,
    packet_origin: Arc<()>,
    stream: Option<FrameStream<NativeFrameJob, NativeFrameError>>,
    output: EmitterHandle,
    output_format: PixelFormat,
    viewport: Viewport,
    renderer_config: RetainedFrameRendererConfig,
}

/// A scene packet with the camera and light observed at its capture boundary.
///
/// Create this through [`NativeFramePipeline::freeze_packet`] while observing
/// the scene capture. Later camera updates cannot change these pixels. The
/// packet belongs to that pipeline; another pipeline refuses it before any
/// output sequence or capacity is reserved.
///
/// This owner-thread value retains the ordinary replay packet, including any
/// journal-shared snapshot. Its callback-free render projection is made only
/// after [`NativeFramePipeline::capture_packet`] admits bounded output capacity.
#[derive(Clone)]
pub struct NativeFramePacket {
    packet: fmn_anim::FramePacket,
    camera: Option<Camera>,
    origin: Arc<()>,
}

impl NativeFramePacket {
    /// The original frame timing and keyed RNG identity.
    #[must_use]
    pub fn metadata(&self) -> fmn_anim::FrameMetadata {
        self.packet.metadata()
    }
}

enum NativeCompiler {
    Vector(Box<VectorFrameCompiler>),
    Camera(Box<CameraCompiler>),
}

impl NativeFramePipeline {
    /// Compose a pipeline whose encoded output receives one native movie grade.
    /// Pass the identity grade for PNG, GIF, Y4M, preview or ungraded output.
    /// Grading preserves output orientation, alpha and the negotiated precision.
    ///
    /// # Errors
    /// As [`Self::new`]. The grade is validated when constructed.
    pub fn new_with_color_grade(
        plan: ExecutionPlan,
        config: RetainedFrameRendererConfig,
        camera: Option<Camera>,
        output: EmitterHandle,
        color_grade: VideoColorGrade,
    ) -> Result<Self, RenderError> {
        Self::with_projection_cache_budget_and_color_grade(
            plan,
            config,
            camera,
            output,
            PixelTileCache::DEFAULT_PREFIX_BUDGET_BYTES,
            0,
            0,
            color_grade,
        )
    }

    /// Compose the existing runtime, Lumen renderer and ordered output ring.
    ///
    /// # Errors
    /// Refuses invalid renderer configuration or failure to start workers.
    pub fn new(
        plan: ExecutionPlan,
        config: RetainedFrameRendererConfig,
        camera: Option<Camera>,
        output: EmitterHandle,
    ) -> Result<Self, RenderError> {
        Self::with_prefix_cache_budget(
            plan,
            config,
            camera,
            output,
            PixelTileCache::DEFAULT_PREFIX_BUDGET_BYTES,
        )
    }

    /// Compose a pipeline with an explicit static-prefix cache allowance per team.
    ///
    /// `max_prefix_bytes_per_team` bounds accounted key, accumulator and entry
    /// storage; callers must separately allow for container/allocator overhead.
    /// Zero disables prefix reuse without changing pixels or frame admission.
    /// Forced-SSAA fast CPU and fixed-camera routes use zero regardless of this allowance.
    ///
    /// # Errors
    /// As [`Self::new`].
    pub fn with_prefix_cache_budget(
        plan: ExecutionPlan,
        config: RetainedFrameRendererConfig,
        camera: Option<Camera>,
        output: EmitterHandle,
        max_prefix_bytes_per_team: usize,
    ) -> Result<Self, RenderError> {
        Self::with_cache_budgets(plan, config, camera, output, max_prefix_bytes_per_team, 0)
    }

    /// Compose with independently admitted prefix and camera tile allowances.
    ///
    /// Camera storage includes exact keys, pixel capacities and entry metadata,
    /// capped to one raw surface per team. It is additional to retained camera
    /// compiler frames; callers must reserve it and container/allocator headroom.
    /// Zero disables camera tile reuse while preserving whole-frame reuse.
    /// Planar and camera tile payloads replace one another on route changes.
    /// This constructor preserves the ordinary cold projection compiler.
    ///
    /// # Errors
    /// As [`Self::new`].
    pub fn with_cache_budgets(
        plan: ExecutionPlan,
        config: RetainedFrameRendererConfig,
        camera: Option<Camera>,
        output: EmitterHandle,
        max_prefix_bytes_per_team: usize,
        max_camera_bytes_per_team: usize,
    ) -> Result<Self, RenderError> {
        Self::with_projection_cache_budget(
            plan,
            config,
            camera,
            output,
            max_prefix_bytes_per_team,
            max_camera_bytes_per_team,
            0,
        )
    }

    /// Compose with independently admitted prefix, camera tile and projection allowances.
    ///
    /// Camera storage includes exact keys, pixel capacities and entry metadata,
    /// capped to one raw surface per team. It is additional to retained camera
    /// compiler frames; callers must reserve it and container/allocator headroom.
    /// Zero disables camera tile reuse while preserving whole-frame reuse.
    /// Planar and camera tile payloads replace one another on route changes.
    ///
    /// Projection retention is bounded separately per camera compiler, capped
    /// at the renderer's default allowance. Reserve for the preparation
    /// compiler and one possible compiled-camera compiler per render team.
    /// Pending publication metadata and allocator overhead need additional
    /// headroom. Zero preserves the ordinary projection compiler.
    ///
    /// # Errors
    /// As [`Self::new`].
    pub fn with_projection_cache_budget(
        plan: ExecutionPlan,
        config: RetainedFrameRendererConfig,
        camera: Option<Camera>,
        output: EmitterHandle,
        max_prefix_bytes_per_team: usize,
        max_camera_bytes_per_team: usize,
        max_projection_bytes_per_compiler: usize,
    ) -> Result<Self, RenderError> {
        Self::with_projection_cache_budget_and_color_grade(
            plan,
            config,
            camera,
            output,
            max_prefix_bytes_per_team,
            max_camera_bytes_per_team,
            max_projection_bytes_per_compiler,
            VideoColorGrade::default(),
        )
    }

    /// Combine admitted cache budgets with one immutable native movie grade.
    /// This uses the same pipeline and budget rules as
    /// [`Self::with_projection_cache_budget`], applying the grade exactly once
    /// to each reserved output after raster conversion and before publication.
    /// Raw raster caches therefore never contain already-graded pixels.
    ///
    /// # Errors
    /// As [`Self::with_projection_cache_budget`].
    #[allow(clippy::too_many_arguments)]
    pub fn with_projection_cache_budget_and_color_grade(
        plan: ExecutionPlan,
        config: RetainedFrameRendererConfig,
        camera: Option<Camera>,
        output: EmitterHandle,
        max_prefix_bytes_per_team: usize,
        max_camera_bytes_per_team: usize,
        max_projection_bytes_per_compiler: usize,
        color_grade: VideoColorGrade,
    ) -> Result<Self, RenderError> {
        Self::with_output_policy(
            plan,
            config,
            camera,
            output,
            max_prefix_bytes_per_team,
            max_camera_bytes_per_team,
            max_projection_bytes_per_compiler,
            color_grade,
            YuvConversionPolicy::Scoped,
        )
    }

    /// Compose admitted caches, movie grading and a YUV worker lifetime policy.
    ///
    /// Cache and grade behavior match
    /// [`Self::with_projection_cache_budget_and_color_grade`]. Persistent
    /// conversion moves the existing raw raster into its team and returns the
    /// same allocation after successful conversion. It requires an additional
    /// [`YuvConversionPolicy::scratch_bytes`] allowance for every render team;
    /// [`super::RenderOptions`] accounts for that storage automatically.
    ///
    /// # Errors
    /// As [`Self::with_projection_cache_budget_and_color_grade`].
    #[allow(clippy::too_many_arguments)]
    pub fn with_output_policy(
        plan: ExecutionPlan,
        config: RetainedFrameRendererConfig,
        camera: Option<Camera>,
        output: EmitterHandle,
        max_prefix_bytes_per_team: usize,
        max_camera_bytes_per_team: usize,
        max_projection_bytes_per_compiler: usize,
        color_grade: VideoColorGrade,
        yuv_conversion: YuvConversionPolicy,
    ) -> Result<Self, RenderError> {
        Self::with_output_color_policy(
            plan,
            config,
            camera,
            output,
            max_prefix_bytes_per_team,
            max_camera_bytes_per_team,
            max_projection_bytes_per_compiler,
            color_grade,
            yuv_conversion,
            None,
        )
    }

    /// Compose the native pipeline with an explicit output color conversion.
    ///
    /// `hdr_pq` converts the linear raw raster directly to BT.2020/PQ P010;
    /// no eight-bit or SDR-encoded intermediate is involved. The caller must
    /// pair these bytes with [`fmn_output::ColorDescription::hdr_pq`] at its
    /// video boundary. Native certified artifacts must retain `None`.
    ///
    /// # Errors
    /// In addition to [`Self::with_output_policy`], refuses PQ with a certified
    /// execution plan, a non-P010 output, a nonopaque background, SDR grading,
    /// or persistent conversion.
    #[allow(clippy::too_many_arguments)]
    pub fn with_output_color_policy(
        plan: ExecutionPlan,
        config: RetainedFrameRendererConfig,
        camera: Option<Camera>,
        output: EmitterHandle,
        max_prefix_bytes_per_team: usize,
        max_camera_bytes_per_team: usize,
        max_projection_bytes_per_compiler: usize,
        color_grade: VideoColorGrade,
        yuv_conversion: YuvConversionPolicy,
        hdr_pq: Option<HdrPqConfig>,
    ) -> Result<Self, RenderError> {
        if hdr_pq.is_some() {
            if plan.determinism == fmn_runtime::Determinism::Certified {
                return Err(RenderError::Capability(
                    "BT.2020/PQ video conversion is outside the certified artifact set",
                ));
            }
            if plan.output_format != OutputPixelFormat::P010 {
                return Err(RenderError::InvalidOptions(
                    "BT.2020/PQ conversion requires P010 output",
                ));
            }
            if camera
                .as_ref()
                .map_or(config.frame.background.a, |camera| camera.background().a)
                != 1.0
            {
                return Err(RenderError::InvalidOptions(
                    "BT.2020/PQ conversion requires an opaque background",
                ));
            }
            if !color_grade.is_identity() || yuv_conversion != YuvConversionPolicy::Scoped {
                return Err(RenderError::InvalidOptions(
                    "BT.2020/PQ conversion requires identity grading and scoped YUV conversion",
                ));
            }
        }
        // Source demand is synchronous. A smaller output ring could block
        // its producer while the coordinator awaits that same next source
        // value instead of processing the completion that frees the ring.
        if output.stats().capacity != plan.frames_in_flight {
            return Err(RenderError::InvalidOptions(
                "output ring capacity must match the pipeline frame limit",
            ));
        }
        let expected_engine = match plan.engine {
            ExecutionEngine::CertifiedCpu => EngineIdentity::certified(),
            ExecutionEngine::FastCpu => EngineIdentity::fast(),
            ExecutionEngine::Metal | ExecutionEngine::Cuda => {
                return Err(RenderError::Capability(
                    "native frame pipeline requires a CPU execution plan",
                ));
            }
        };
        if config.engine != expected_engine
            || config.tiling.fine_tile != plan.fine_tile
            || config.tiling.macro_tile != plan.macro_tile
        {
            return Err(RenderError::InvalidOptions(
                "renderer identity and tiles must match the execution plan",
            ));
        }
        if plan.frames_in_flight == 0
            || plan.render_teams.is_empty()
            || plan
                .render_teams
                .iter()
                .enumerate()
                .any(|(index, team)| team.role != TeamRole::Render(index) || team.threads() == 0)
        {
            return Err(RenderError::InvalidOptions(
                "frame pipeline requires nonempty indexed render teams",
            ));
        }
        let output_format = match plan.output_format {
            OutputPixelFormat::Rgba8 => PixelFormat::Rgba8,
            OutputPixelFormat::Bgra8 => PixelFormat::Bgra8,
            OutputPixelFormat::Nv12 => PixelFormat::Nv12,
            OutputPixelFormat::P010 => PixelFormat::P010,
            OutputPixelFormat::Rgba16F => {
                return Err(RenderError::Capability(
                    "RGBA16F is a renderer intermediate, not a native output format",
                ));
            }
        };
        let viewport = config.frame.viewport;
        if camera
            .as_ref()
            .is_some_and(|camera| camera.pixel_shape() != (viewport.width, viewport.height))
        {
            return Err(RenderError::InvalidOptions(
                "camera dimensions must match the execution plan",
            ));
        }
        let max_projection_bytes_per_compiler = max_projection_bytes_per_compiler
            .min(RetainedFrameRenderer::DEFAULT_CAMERA_PROJECTION_BUDGET_BYTES);
        let compiler = match &camera {
            Some(_) => NativeCompiler::Camera(Box::new(
                CameraCompiler::with_projection_cache_budget(
                    config,
                    max_projection_bytes_per_compiler,
                )
                .map_err(RenderError::Renderer)?,
            )),
            None => NativeCompiler::Vector(Box::new(
                VectorFrameCompiler::new(config).map_err(RenderError::Renderer)?,
            )),
        };
        let max_prefix_bytes_per_team = if camera.is_none()
            && PixelTileCache::supports_prefix_cache(config.engine, config.frame.aa)
        {
            max_prefix_bytes_per_team
        } else {
            0
        };
        let mut stages = NativeFrameStages::new(
            plan.render_teams.len(),
            compiler,
            max_prefix_bytes_per_team,
            max_camera_bytes_per_team.min(camera_cache_budget_bytes(viewport)),
            max_projection_bytes_per_compiler,
            yuv_conversion,
        );
        stages.color_grade = color_grade;
        for worker in stages.workers.iter() {
            worker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .hdr_pq = hdr_pq;
        }
        let workers = Arc::clone(&stages.workers);
        let stream = FrameStream::new(plan, stages, |_, output| {
            output.publish().map_err(NativeFrameError::Emitter)
        })
        .map_err(RenderError::Pipeline)?;
        Ok(Self {
            workers,
            camera,
            packet_origin: Arc::new(()),
            stream: Some(stream),
            output,
            output_format,
            viewport,
            renderer_config: config,
        })
    }

    /// Apply a camera pose and light update to subsequent captures only.
    ///
    /// Earlier jobs keep their frozen camera data. The retained camera's
    /// revision stays monotone across updates, so a new pose cannot reuse an
    /// earlier pose's projection cache. Camera policy (pixel shape, frame
    /// rate, background, samples and point-norm bound) stays fixed.
    ///
    /// Validation precedes mutation or frame admission. A rejected update
    /// leaves the current camera usable and consumes no sequence number.
    ///
    /// # Errors
    /// Refuses non-camera pipelines, cancelled streams, invalid camera values,
    /// or changes to immutable capture policy.
    pub fn update_camera(&mut self, config: CameraConfig) -> Result<(), RenderError> {
        let stream = self
            .stream
            .as_ref()
            .ok_or(RenderError::Pipeline(FrameStreamError::Closed))?;
        if stream.cancellation_token().is_cancelled() {
            return Err(RenderError::Pipeline(FrameStreamError::Closed));
        }
        let Some(camera) = &mut self.camera else {
            return Err(RenderError::InvalidOptions(
                "camera updates require a camera pipeline",
            ));
        };
        let candidate = Camera::new(config).map_err(RenderError::Camera)?;
        if candidate.pixel_shape() != camera.pixel_shape()
            || candidate.fps() != camera.fps()
            || candidate.background() != camera.background()
            || candidate.samples() != camera.samples()
            || candidate.max_allowable_norm() != camera.max_allowable_norm()
        {
            return Err(RenderError::InvalidOptions(
                "camera updates must preserve capture policy",
            ));
        }
        let mut next = camera.clone();
        let from = camera.frame();
        let to = candidate.frame();
        if from.center() != to.center()
            || from.shape() != to.shape()
            || from.orientation() != to.orientation()
            || from.field_of_view() != to.field_of_view()
            || from.euler_axes() != to.euler_axes()
        {
            *next.frame_mut() = to.clone();
        }
        if next.light_source_position() != candidate.light_source_position() {
            next.set_light_source_position(candidate.light_source_position())
                .map_err(RenderError::Camera)?;
        }
        *camera = next;
        Ok(())
    }

    /// Admit and freeze one captured scene without transferring callbacks.
    ///
    /// Sequences must be reserved in increasing output order. Both pipeline
    /// and output capacity are acquired BEFORE freezing, including with one
    /// slot. The in-order preparation worker materializes and compiles the
    /// frozen state; the scene owner may advance while this work runs.
    /// Only the rooted picture crosses this boundary; detached scene history
    /// stays with its owner. Camera and light values are frozen separately.
    ///
    /// # Errors
    /// Refuses closed/cancelled work or output admission immediately. Invalid
    /// scene data and compilation failures are asynchronous stage errors,
    /// recovered by `finish`; a later admission can first report a closed stream.
    pub fn capture(
        &mut self,
        stage: &fmn_mobject::Stage,
        sequence: u64,
    ) -> Result<(), RenderError> {
        self.capture_with(sequence, self.camera.clone(), || {
            stage.freeze_visible_render_state()
        })
    }

    /// Bind the current camera and light to an observed scene packet.
    ///
    /// Call at the capture boundary, before advancing or editing the camera.
    /// The returned packet may be retained while scene and camera state change,
    /// then submitted to this same pipeline with [`Self::capture_packet`]. No
    /// output sequence or pipeline slot is reserved here, and no scene is
    /// materialized or projected. Caller-retained packets have their own memory
    /// lifetime, like replay-journal snapshots.
    #[must_use]
    pub fn freeze_packet(&self, packet: fmn_anim::FramePacket) -> NativeFramePacket {
        NativeFramePacket {
            packet,
            camera: self.camera.clone(),
            origin: Arc::clone(&self.packet_origin),
        }
    }

    /// Consume an already observed frame without materializing another arena
    /// or cloning its snapshot metadata on the scene owner.
    ///
    /// Admission precedes conversion into the callback-free render projection.
    /// Updater references from the packet are released only on this calling
    /// thread. A packet retained by a journal keeps its full replay state.
    /// The worker receives only the rooted picture, so detached targets and
    /// saved states do not multiply the in-flight record payload.
    /// The packet's exact capture time, records, camera, light and handle domain survive;
    /// `sequence` is the independent ordered output index.
    ///
    /// # Errors
    /// As [`Self::capture`]. A packet frozen by another pipeline is refused
    /// before capacity or sequence admission. Compilation errors are recovered
    /// by `finish`.
    pub fn capture_packet(
        &mut self,
        packet: NativeFramePacket,
        sequence: u64,
    ) -> Result<(), RenderError> {
        if !Arc::ptr_eq(&packet.origin, &self.packet_origin) {
            return Err(RenderError::InvalidOptions(
                "captured packet belongs to a different frame pipeline",
            ));
        }
        self.capture_with(sequence, packet.camera, || {
            packet.packet.into_visible_render_state()
        })
    }

    fn capture_with(
        &mut self,
        sequence: u64,
        camera: Option<Camera>,
        freeze: impl FnOnce() -> FrozenRenderState,
    ) -> Result<(), RenderError> {
        let stream = self
            .stream
            .as_mut()
            .ok_or(RenderError::Pipeline(FrameStreamError::Closed))?;
        let permit = stream.reserve().map_err(RenderError::Pipeline)?;
        let output = self
            .output
            .reserve(sequence)
            .map_err(RenderError::Emitter)?;
        let layout = output.frame().layout();
        if layout.format() != self.output_format
            || layout.width() != self.viewport.width
            || layout.height() != self.viewport.height
        {
            return Err(RenderError::InvalidOptions(
                "output ring layout must match the frame execution plan",
            ));
        }
        let frame = NativeFrameInput::Frozen {
            state: freeze(),
            camera,
        };
        permit
            .submit(sequence, NativeFrameJob { frame, output })
            .map_err(|_| RenderError::Pipeline(FrameStreamError::Closed))
    }

    /// Queue a compiled frame without reconstructing its scene on the caller.
    ///
    /// The bundle's proven pure law or verbatim recorded state runs on the
    /// assigned render team. Only immutable canonical input crosses threads;
    /// the reconstructed arena and its compiler remain worker-local. A worker
    /// retains at most one decoded pure endpoint pair between frames. The job
    /// keeps its original clock index even when output sequences are rebased
    /// for a range or subdivision. Current camera pose is frozen on admission.
    ///
    /// This replays compiled FMTL inputs. It does not declare arbitrary native
    /// callbacks pure or rerun updater closures on workers. Decoded geometry
    /// and endpoint storage are additional to the pixel-only execution budget.
    /// Camera jobs require one retained raw frame per active render team.
    ///
    /// # Errors
    /// Refuses closed output, incompatible layouts or invalid admission order.
    /// Worker reconstruction/render errors are retained by `finish`.
    pub fn capture_compiled(
        &mut self,
        job: TimelineFrameJob,
        sequence: u64,
    ) -> Result<(), RenderError> {
        if job.has_camera_track() && self.camera.is_none() {
            return Err(RenderError::Capability(
                "camera-bearing FMTL requires a camera-aware CPU execution plan",
            ));
        }
        let frame = NativeFrame::Compiled {
            job,
            config: self.renderer_config,
            camera: self.camera.clone(),
        };
        self.capture_ready(frame, sequence)
    }

    /// Queue one native pure-play sample for interpolation on its render team.
    ///
    /// The job shares a callback-free begin program, never a live scene or
    /// trait object. Sampling, interpolation, compilation and rasterization
    /// stay under the same in-flight permit and ordered output reservation.
    /// Camera pose is frozen at admission; the worker uses the same Lumen
    /// compiler and conversion kernels as compiled replay. Program/record
    /// storage is additional to the existing pixel-only memory budget.
    ///
    /// # Errors
    /// As `capture_compiled`; worker failures are recovered by `finish`.
    pub fn capture_pure(&mut self, job: PureFrameJob, sequence: u64) -> Result<(), RenderError> {
        let frame = NativeFrame::Pure {
            job,
            config: self.renderer_config,
            camera: self.camera.clone(),
        };
        self.capture_ready(frame, sequence)
    }

    /// Queue a camera-rig sample without materializing its Stage on the owner.
    /// The rig contains handles only; the immutable program owns their records.
    /// The base is the already-admitted camera policy, shared with serial
    /// captures. Every worker samples the rig after its native interpolation.
    pub(super) fn capture_pure_camera_rig(
        &mut self,
        job: PureFrameJob,
        sequence: u64,
        rig: fmn_scene::CameraRig,
        base: CameraConfig,
    ) -> Result<(), RenderError> {
        let frame = NativeFrame::RigPure {
            job,
            config: self.renderer_config,
            rig,
            base,
        };
        self.capture_ready(frame, sequence)
    }

    /// Queue a pure sample whose planar/camera route is selected after native
    /// interpolation on the render worker. The supplied camera is immutable
    /// capture data, never a host callback. Its native light handle is sampled
    /// from that frame's reconstructed Stage, including animated lights.
    ///
    /// This is the portal's existing adaptive policy: planar geometry under
    /// the default camera uses the selected CPU engine; camera-bound geometry
    /// uses Lumen's ordinary camera renderer. A Transform may enter and leave
    /// the camera route within one segment without changing either behavior.
    /// The fixed-route `capture_pure` contract is unchanged.
    ///
    /// # Errors
    /// Rejects incompatible camera dimensions before reserving output. Native
    /// geometry/light/worker failures are joined by `finish` as usual.
    pub fn capture_pure_adaptive(
        &mut self,
        job: PureFrameJob,
        sequence: u64,
        camera: NativeAdaptiveCamera,
    ) -> Result<(), RenderError> {
        if camera.pixel_shape() != (self.viewport.width, self.viewport.height) {
            return Err(RenderError::InvalidOptions(
                "adaptive camera dimensions must match the frame execution plan",
            ));
        }
        let frame = NativeFrame::AdaptivePure {
            job,
            config: self.renderer_config,
            camera,
        };
        self.capture_ready(frame, sequence)
    }

    fn capture_ready(&mut self, frame: NativeFrame, sequence: u64) -> Result<(), RenderError> {
        #[cfg(feature = "planted-frame-allocation")]
        for _ in 0..super::PLANTED_FRAME_ALLOCATIONS.load(std::sync::atomic::Ordering::Relaxed) {
            std::hint::black_box(Vec::<u8>::with_capacity(1));
        }
        let stream = self
            .stream
            .as_mut()
            .ok_or(RenderError::Pipeline(FrameStreamError::Closed))?;
        let permit = stream.reserve().map_err(RenderError::Pipeline)?;
        let output = self
            .output
            .reserve(sequence)
            .map_err(RenderError::Emitter)?;
        let layout = output.frame().layout();
        if layout.format() != self.output_format
            || layout.width() != self.viewport.width
            || layout.height() != self.viewport.height
        {
            return Err(RenderError::InvalidOptions(
                "output ring layout must match the frame execution plan",
            ));
        }
        let frame = NativeFrameInput::Ready(frame);
        permit
            .submit(sequence, NativeFrameJob { frame, output })
            .map_err(|_| RenderError::Pipeline(FrameStreamError::Closed))
    }

    /// Drain prior raster/conversion jobs without closing the capture stream.
    ///
    /// Earlier output reservations have been published in sequence when this
    /// returns. The emitter still owns their asynchronous delivery and final
    /// artifact commit; this barrier does not finalize an output sink. No
    /// extra frame or sequence number is generated, and captures may resume.
    ///
    /// # Errors
    /// Refuses cancellation or a failed stage. Call `finish` to recover the
    /// original stage failure and its joined resource counters.
    pub fn flush(&mut self) -> Result<fmn_runtime::BarrierContext, RenderError> {
        let result = self
            .stream
            .as_mut()
            .ok_or(RenderError::Pipeline(FrameStreamError::Closed))?
            .flush()
            .map_err(RenderError::Pipeline);
        if result.is_err() {
            self.output.cancel();
        }
        result
    }

    /// Seal capture input while already-admitted frames continue draining.
    ///
    /// This does not join workers or finalize the output generation. A caller
    /// can use another planned render team while this prefix drains, then
    /// call [`Self::finish`] to recover the complete result and release it.
    ///
    /// # Errors
    /// Refuses an already-finished pipeline. Stage failures remain for `finish`.
    pub fn close_input(&mut self) -> Result<(), RenderError> {
        self.stream
            .as_mut()
            .ok_or(RenderError::Pipeline(FrameStreamError::Closed))?
            .close_input();
        Ok(())
    }

    /// Drain and join all frame stages. This does NOT publish the artifact.
    ///
    /// # Errors
    /// Preserves the original stage failure and its final resource counters.
    pub fn finish(self) -> Result<PipelineStats, RenderError> {
        self.finish_with_tile_stats().map(|(pipeline, _)| pipeline)
    }

    /// Drain the pipeline and collect each team's final tile decisions.
    /// Workers update private counters during rendering. Aggregation occurs
    /// only after all render and output jobs have successfully joined.
    ///
    /// # Errors
    /// As [Self::finish].
    pub fn finish_with_tile_stats(
        mut self,
    ) -> Result<(PipelineStats, NativeTileStats), RenderError> {
        let stream = self
            .stream
            .take()
            .ok_or(RenderError::Pipeline(FrameStreamError::Closed))?;
        let result = stream.finish().map_err(RenderError::Pipeline);
        if result.is_err() {
            self.output.cancel();
        }
        let pipeline = result?;
        let mut tiles = NativeTileStats::default();
        for worker in self.workers.iter() {
            tiles.merge(
                worker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .tile_stats,
            );
        }
        Ok((pipeline, tiles))
    }
}

impl Drop for NativeFramePipeline {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            self.output.cancel();
            let _ = stream.cancel();
        }
    }
}

#[cfg(test)]
mod handoff_tests {
    #![allow(clippy::expect_used)]

    use super::*;

    fn camera_fixture() -> (fmn_mobject::Stage, RetainedFrameRendererConfig, Camera) {
        let background = fmn_core::color::LinearRgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        };
        let config = RetainedFrameRendererConfig {
            frame: fmn_render::FrameConfig::new(
                Viewport {
                    width: 16,
                    height: 16,
                },
                fmn_render::ScreenMap {
                    scale: 2.0,
                    origin: [8.0, 8.0],
                    y_up: true,
                },
                background,
            ),
            tiling: fmn_render::Tiling {
                macro_tile: 16,
                fine_tile: 8,
            },
            engine: EngineIdentity::certified(),
            threads: 1,
        };
        let camera = Camera::new(CameraConfig {
            resolution: (16, 16),
            background,
            ..CameraConfig::default()
        })
        .expect("valid camera");
        let mut buffer = fmn_mobject::RecordBuffer::new(fmn_mobject::RecordSchema::vmobject(), 3)
            .expect("small triangle");
        buffer.write_range(
            "point",
            0,
            &[-2.0, -1.5, 0.0, 0.0, 1.5, 0.0, 2.0, -1.5, 0.0],
        );
        buffer.write_range("fill_rgba", 0, &[0.2, 0.6, 1.0, 1.0].repeat(3));
        let mut stage = fmn_mobject::Stage::new();
        let mob = stage.add(fmn_mobject::Mobject::from_buffer(buffer));
        stage.add_to_scene(mob).expect("live triangle root");
        (stage, config, camera)
    }

    fn parallel_conversion_fixture() -> (fmn_mobject::Stage, RetainedFrameRendererConfig, Camera) {
        let (stage, mut config, _) = camera_fixture();
        config.frame.viewport = Viewport {
            width: 128,
            height: 256,
        };
        config.frame.map = fmn_render::ScreenMap {
            scale: 32.0,
            origin: [64.0, 128.0],
            y_up: true,
        };
        let mut settings = CameraConfig {
            resolution: (128, 256),
            background: config.frame.background,
            ..CameraConfig::default()
        };
        settings.frame.set_shape([4.0, 8.0]).unwrap();
        (stage, config, Camera::new(settings).unwrap())
    }

    #[test]
    fn hdr_pq_reconstructed_frames_reject_translucent_recorded_backgrounds() {
        use fmn_output::{EmitterConfig, OrderedEmitter, SinkBinding, SinkWrite};

        let (stage, config, camera) = camera_fixture();
        let stages = NativeFrameStages::new(
            1,
            NativeCompiler::Camera(Box::new(CameraCompiler::new(config).unwrap())),
            0,
            0,
            0,
            YuvConversionPolicy::Scoped,
        );
        stages.workers[0].lock().unwrap().hdr_pq = Some(HdrPqConfig::default());
        let emitter = OrderedEmitter::new(
            EmitterConfig::new(FrameLayout::tight(PixelFormat::P010, 16, 16).unwrap(), 1, 0)
                .unwrap(),
            vec![SinkBinding::reliable("hdr", |_, _: &FrameBuffer| {
                Ok(SinkWrite::Consumed)
            })],
        )
        .unwrap();
        let mut output = emitter.handle().reserve(0).unwrap();
        output.frame_mut().as_bytes_mut().fill(0xA5);
        let team = TeamPlan {
            role: TeamRole::Render(0),
            cpu_ids: vec![0],
            locality_lanes: vec![],
            scratch_bytes_per_worker: 0,
            shares_cores: false,
        };
        let mut translucent = config;
        translucent.frame.background.a = 0.5;
        let mut recorded_camera = camera.clone();
        recorded_camera
            .set_background(translucent.frame.background)
            .unwrap();
        for (policy, camera) in [(config, Some(recorded_camera)), (translucent, None)] {
            let error = stages
                .rasterize_reconstructed(&stage, policy, camera, &team, &mut output)
                .unwrap_err();
            assert!(error.to_string().contains("opaque background"));
            assert!(output.frame().as_bytes().iter().all(|byte| *byte == 0xA5));
            let worker = stages.workers[0].lock().unwrap();
            assert!(worker.compiled_camera.is_none());
            assert!(worker.compiled_vector.is_none());
        }
        stages
            .rasterize_reconstructed(&stage, config, Some(camera), &team, &mut output)
            .unwrap();
        output.publish().unwrap();
        emitter.finish().unwrap();
    }

    #[test]
    fn hdr_pq_workers_preserve_highlights_on_fresh_and_cached_camera_and_vector_frames() {
        let profile = HdrPqConfig::default();
        let mut oracle_camera = None;
        let mut oracle_vector = None;
        for threads in [1, 4, 16] {
            let (stage, mut config, _) = parallel_conversion_fixture();
            let background = fmn_core::color::LinearRgba {
                r: 4.0,
                g: 4.0,
                b: 4.0,
                a: 1.0,
            };
            config.frame.background = background;
            let mut settings = CameraConfig {
                resolution: (128, 256),
                background,
                ..CameraConfig::default()
            };
            settings.frame.set_shape([4.0, 8.0]).unwrap();
            let camera = Camera::new(settings).unwrap();
            let mut camera_compiler = CameraCompiler::new(config).unwrap();
            let mut vector_compiler = VectorFrameCompiler::new(config).unwrap();
            let camera_frame = camera_compiler
                .prepare_with_camera(&stage, &camera)
                .unwrap();
            let vector_frame = vector_compiler.capture(&stage, 0).unwrap();
            let mut worker = RenderWorker {
                hdr_pq: Some(profile),
                ..RenderWorker::default()
            };
            let layout = FrameLayout::tight(PixelFormat::P010, 128, 256).unwrap();
            let mut output = FrameBuffer::new(layout.clone());
            let mut expected = FrameBuffer::new(layout.clone());
            for camera_route in [true, false, true, false] {
                let raw = if camera_route {
                    camera_frame.render(1).unwrap()
                } else {
                    vector_frame
                        .render_cached(
                            1,
                            &mut FrameArena::default(),
                            &mut PixelTileCache::with_budgets(0, 0),
                        )
                        .unwrap()
                        .0
                };
                rgba16f_to_p010_hdr_pq_threaded(
                    &raw,
                    &mut expected,
                    ColorRange::Limited,
                    ChromaSiting::Left,
                    profile,
                    1,
                )
                .unwrap();
                let background_code =
                    u16::from_le_bytes([expected.as_bytes()[0], expected.as_bytes()[1]]) >> 6;
                assert!(
                    (702..=704).contains(&background_code),
                    "linear 4.0 must reach PQ's 812-nit code, not an SDR white clamp"
                );
                for _ in 0..2 {
                    output.as_bytes_mut().fill(0xA5);
                    if camera_route {
                        worker
                            .render_camera(&camera_frame, threads, &mut output)
                            .unwrap();
                    } else {
                        worker
                            .render_vector(&vector_frame, threads, &mut output)
                            .unwrap();
                    }
                    assert_eq!(output.as_bytes(), expected.as_bytes());
                }
                let oracle = if camera_route {
                    &mut oracle_camera
                } else {
                    &mut oracle_vector
                };
                assert_eq!(
                    output.as_bytes(),
                    oracle
                        .get_or_insert_with(|| output.as_bytes().to_vec())
                        .as_slice(),
                    "HDR conversion changed at {threads} threads"
                );
                let mut sdr = FrameBuffer::new(layout.clone());
                convert_into(&raw, &mut sdr, 1).unwrap();
                assert_ne!(output.as_bytes(), sdr.as_bytes());
            }
        }
    }

    #[test]
    fn persistent_yuv_reuses_workers_and_raw_pixels_across_camera_and_vector_jobs() {
        for format in [PixelFormat::Nv12, PixelFormat::P010] {
            let (mut stage, config, camera) = parallel_conversion_fixture();
            let moving = stage.roots()[0];
            let mut camera_compiler = CameraCompiler::new(config).unwrap();
            let mut vector_compiler = VectorFrameCompiler::new(config).unwrap();
            let mut worker = RenderWorker {
                yuv_conversion: YuvConversionPolicy::Persistent,
                ..RenderWorker::default()
            };
            let layout = FrameLayout::tight(format, 128, 256).unwrap();
            let mut output = FrameBuffer::new(layout.clone());
            let mut expected = FrameBuffer::new(layout.clone());
            let mut allocation = None;
            let mut started = None;
            for step in 0..3 {
                stage.shift(moving, [0.125, 0.0, 0.0]);
                let frame = camera_compiler
                    .prepare_with_camera(&stage, &camera)
                    .unwrap();
                let raw = frame.render(1).unwrap();
                convert_into(&raw, &mut expected, 1).unwrap();
                assert!(!worker.render_camera(&frame, 4, &mut output).unwrap());
                assert_eq!(output.as_bytes(), expected.as_bytes());
                let current = worker.spare.as_ref().unwrap().0.as_bytes().as_ptr();
                assert_eq!(current, *allocation.get_or_insert(current));

                output.as_bytes_mut().fill(0xA5);
                assert!(worker.render_camera(&frame, 4, &mut output).unwrap());
                assert_eq!(output.as_bytes(), expected.as_bytes());

                let vector = vector_compiler.capture(&stage, 0).unwrap();
                let (raw, _) = vector
                    .render_cached(
                        1,
                        &mut FrameArena::default(),
                        &mut PixelTileCache::with_budgets(0, 0),
                    )
                    .unwrap();
                convert_into(&raw, &mut expected, 1).unwrap();
                worker.render_vector(&vector, 4, &mut output).unwrap();
                assert_eq!(output.as_bytes(), expected.as_bytes());
                let (raster, serial) = worker.spare.as_ref().unwrap();
                assert_eq!(Some(raster.as_bytes().as_ptr()), allocation);
                assert!(serial.is_some());
                assert!(worker.camera_pixels.upgrade().is_none());

                let raw = frame.render(1).unwrap();
                convert_into(&raw, &mut expected, 1).unwrap();
                assert!(!worker.render_camera(&frame, 4, &mut output).unwrap());
                assert_eq!(output.as_bytes(), expected.as_bytes());
                let (raster, serial) = worker.spare.as_ref().unwrap();
                assert_eq!(Some(raster.as_bytes().as_ptr()), allocation);
                assert_eq!(*serial, None);
                let stats = worker.conversion_team.as_ref().unwrap().stats();
                assert!(stats.workers_spawned > 0);
                assert_eq!(
                    stats.workers_spawned,
                    *started.get_or_insert(stats.workers_spawned)
                );
                assert_eq!(stats.frames_completed, (step + 1) * 4);
                assert_eq!(stats.band_buffer_bytes, layout.total_bytes());
                assert_eq!(
                    stats.band_buffer_bytes,
                    YuvConversionPolicy::Persistent.scratch_bytes(&layout, 4)
                );
            }
        }
    }

    #[test]
    fn persistent_yuv_failure_discards_the_recycled_camera_or_vector_surface() {
        for format in [PixelFormat::Nv12, PixelFormat::P010] {
            let (stage, config, camera) = parallel_conversion_fixture();
            let mut camera_compiler = CameraCompiler::new(config).unwrap();
            let frame = camera_compiler
                .prepare_with_camera(&stage, &camera)
                .unwrap();
            let mut worker = RenderWorker {
                yuv_conversion: YuvConversionPolicy::Persistent,
                ..RenderWorker::default()
            };
            let mut output = FrameBuffer::new(FrameLayout::tight(format, 128, 256).unwrap());
            worker.render_camera(&frame, 4, &mut output).unwrap();
            let expected = output.as_bytes().to_vec();
            let starts = worker
                .conversion_team
                .as_ref()
                .unwrap()
                .stats()
                .workers_spawned;
            let mut wrong_size = FrameBuffer::new(FrameLayout::tight(format, 64, 256).unwrap());
            wrong_size.as_bytes_mut().fill(0xA5);
            assert!(matches!(
                worker.render_camera(&frame, 4, &mut wrong_size),
                Err(NativeFrameError::Frame(FrameError::DimensionMismatch))
            ));
            assert!(worker.spare.is_none());
            assert!(worker.camera_pixels.upgrade().is_none());
            assert!(wrong_size.as_bytes().iter().all(|byte| *byte == 0xA5));
            assert!(!worker.render_camera(&frame, 4, &mut output).unwrap());
            assert_eq!(output.as_bytes(), expected);

            let vector = VectorFrameCompiler::new(config)
                .unwrap()
                .capture(&stage, 0)
                .unwrap();
            worker.render_vector(&vector, 4, &mut output).unwrap();
            let expected = output.as_bytes().to_vec();
            assert!(worker.spare.as_ref().unwrap().1.is_some());
            assert!(matches!(
                worker.render_vector(&vector, 4, &mut wrong_size),
                Err(NativeFrameError::Frame(FrameError::DimensionMismatch))
            ));
            assert!(worker.spare.is_none());
            assert!(worker.camera_pixels.upgrade().is_none());
            assert!(wrong_size.as_bytes().iter().all(|byte| *byte == 0xA5));
            worker.render_vector(&vector, 4, &mut output).unwrap();
            assert_eq!(output.as_bytes(), expected);
            let stats = worker.conversion_team.as_ref().unwrap().stats();
            assert_eq!(stats.workers_spawned, starts);
            assert_eq!(stats.frames_completed, 4);
        }
    }

    #[test]
    fn camera_team_recycles_raw_pixels_and_clears_vector_resume_state() {
        let (stage, config, mut camera) = camera_fixture();
        let mut renderer = CameraCompiler::new(config).expect("retained renderer");
        let mut worker = RenderWorker::default();
        let layout =
            fmn_frame::FrameLayout::tight(PixelFormat::Rgba8, 16, 16).expect("output layout");
        let mut output = FrameBuffer::new(layout.clone());
        let initial = renderer
            .prepare_with_camera(&stage, &camera)
            .expect("first camera job");
        worker
            .render_camera(&initial, 1, &mut output)
            .expect("first camera raster");
        let first_bits = output.as_bytes().to_vec();
        let allocation = worker
            .spare
            .as_ref()
            .expect("retained raster")
            .0
            .as_bytes()
            .as_ptr();
        for (center, threads) in [0.5, 1.5, 2.5].into_iter().zip([1, 4, 16]) {
            camera
                .frame_mut()
                .set_center([center, 0.0, 0.0])
                .expect("camera motion");
            let frame = renderer
                .prepare_with_camera(&stage, &camera)
                .expect("camera capture");
            let fresh = frame.render(1).expect("fresh reference raster");
            let mut expected = FrameBuffer::new(layout.clone());
            convert_into(&fresh, &mut expected, 1).expect("reference conversion");
            assert!(
                !worker
                    .render_camera(&frame, threads, &mut output)
                    .expect("recycled raster")
            );
            let (raster, token) = worker.spare.as_ref().expect("retained raster");
            assert_eq!(raster.as_bytes().as_ptr(), allocation);
            assert_eq!(*token, None);
            assert_eq!(output.as_bytes(), expected.as_bytes());
        }
        assert_ne!(output.as_bytes(), first_bits);
        let mut compiler = VectorFrameCompiler::new(config).expect("vector compiler");
        let vector = compiler.capture(&stage, 0).expect("vector frame");
        worker
            .render_vector(&vector, 1, &mut output)
            .expect("vector raster");
        let vector_bits = output.as_bytes().to_vec();
        let (raster, token) = worker.spare.as_ref().expect("retained vector raster");
        assert_eq!(raster.as_bytes().as_ptr(), allocation);
        assert!(token.is_some());
        assert!(worker.camera_pixels.upgrade().is_none());
        assert!(
            !worker
                .render_camera(&initial, 4, &mut output)
                .expect("camera after vector")
        );
        assert_eq!(output.as_bytes(), first_bits);
        assert_eq!(worker.spare.as_ref().expect("camera raster").1, None);
        worker
            .render_vector(&vector, 4, &mut output)
            .expect("vector after camera");
        assert_eq!(output.as_bytes(), vector_bits);
        assert_eq!(
            worker
                .spare
                .as_ref()
                .expect("reused vector raster")
                .0
                .as_bytes()
                .as_ptr(),
            allocation
        );
    }

    #[test]
    fn failed_camera_conversion_discards_the_recycled_surface() {
        let (stage, config, camera) = camera_fixture();
        let mut renderer = CameraCompiler::new(config).expect("retained renderer");
        let frame = renderer
            .prepare_with_camera(&stage, &camera)
            .expect("camera job");
        let mut worker = RenderWorker::default();
        let mut output = FrameBuffer::new(
            fmn_frame::FrameLayout::tight(PixelFormat::Rgba8, 16, 16).expect("valid output"),
        );
        worker
            .render_camera(&frame, 1, &mut output)
            .expect("initial render");
        let expected = output.as_bytes().to_vec();
        let mut wrong_size = FrameBuffer::new(
            fmn_frame::FrameLayout::tight(PixelFormat::Rgba8, 8, 8).expect("small output"),
        );
        assert!(matches!(
            worker.render_camera(&frame, 1, &mut wrong_size),
            Err(NativeFrameError::Frame(FrameError::DimensionMismatch))
        ));
        assert!(worker.spare.is_none());
        assert!(worker.camera_pixels.upgrade().is_none());
        assert!(
            !worker
                .render_camera(&frame, 4, &mut output)
                .expect("fresh raster after failure")
        );
        assert_eq!(output.as_bytes(), expected);
        assert!(worker.spare.is_some());
    }

    #[test]
    fn repeated_camera_jobs_reuse_pixels_but_convert_each_output_slot() {
        let (stage, config, camera) = camera_fixture();
        let mut compiler = CameraCompiler::new(config).expect("camera compiler");
        let initial = compiler
            .prepare_with_camera(&stage, &camera)
            .expect("initial capture");
        let fresh = initial.render(1).expect("independent serial raster");
        let mut worker = RenderWorker::default();
        let mut calls = 0;
        for format in [
            PixelFormat::Rgba8,
            PixelFormat::Bgra8,
            PixelFormat::Nv12,
            PixelFormat::P010,
        ] {
            let layout = fmn_frame::FrameLayout::tight(format, 16, 16).expect("output layout");
            let mut expected = FrameBuffer::new(layout.clone());
            convert_into(&fresh, &mut expected, 1).expect("fresh output conversion");
            for threads in [1, 4, 16] {
                let repeated = compiler
                    .prepare_with_camera(&stage, &camera)
                    .expect("unchanged capture");
                assert!(Arc::ptr_eq(&initial, &repeated));
                let mut output = FrameBuffer::new(layout.clone());
                output.plane_mut(0).fill(0xA5);
                let reused = worker
                    .render_camera(&repeated, threads, &mut output)
                    .expect("worker capture");
                assert_eq!(reused, calls != 0);
                assert_eq!(output.as_bytes(), expected.as_bytes());
                calls += 1;
            }
        }
        let layout = fmn_frame::FrameLayout::tight(PixelFormat::Rgba8, 16, 16).unwrap();
        let mut output = FrameBuffer::new(layout);
        output.plane_mut(0).fill(0x3C);
        let before = output.as_bytes().to_vec();
        assert!(matches!(
            worker.render_camera(&initial, 0, &mut output),
            Err(NativeFrameError::Renderer(
                RetainedFrameRendererError::InvalidThreads
            ))
        ));
        assert_eq!(output.as_bytes(), before);
        assert!(worker.render_camera(&initial, 1, &mut output).unwrap());
    }

    #[test]
    fn worker_pixel_keys_do_not_keep_expired_captures_alive() {
        let (stage, config, camera) = camera_fixture();
        let mut compiler = CameraCompiler::new(config).expect("camera compiler");
        let first = compiler.prepare_with_camera(&stage, &camera).unwrap();
        let weak = Arc::downgrade(&first);
        let mut worker = RenderWorker::default();
        let layout = fmn_frame::FrameLayout::tight(PixelFormat::Rgba8, 16, 16).unwrap();
        let mut output = FrameBuffer::new(layout.clone());
        assert!(!worker.render_camera(&first, 1, &mut output).unwrap());
        let original = output.as_bytes().to_vec();
        let changed = Camera::new(CameraConfig {
            resolution: (16, 16),
            background: fmn_core::color::LinearRgba {
                r: 0.3,
                g: 0.1,
                b: 0.2,
                a: 1.0,
            },
            ..CameraConfig::default()
        })
        .unwrap();
        assert_eq!(camera.revision(), changed.revision());
        let next = compiler.prepare_with_camera(&stage, &changed).unwrap();
        assert!(!first.same_capture(&next));
        drop(first);
        assert!(weak.upgrade().is_none());
        assert!(worker.camera_pixels.upgrade().is_none());
        assert!(!worker.render_camera(&next, 4, &mut output).unwrap());
        assert_ne!(original, output.as_bytes());
        let raw = next.render(1).unwrap();
        let mut expected = FrameBuffer::new(layout);
        convert_into(&raw, &mut expected, 1).unwrap();
        assert_eq!(output.as_bytes(), expected.as_bytes());
        let repeated = compiler.prepare_with_camera(&stage, &changed).unwrap();
        assert!(worker.render_camera(&repeated, 16, &mut output).unwrap());
        drop(repeated);
        drop(next);
        drop(compiler);
        assert!(worker.camera_pixels.upgrade().is_none());
        assert!(
            worker.spare.is_some(),
            "only reusable pixel storage remains"
        );
    }

    #[test]
    fn camera_projection_reuse_respects_compiler_budgets_and_output_slots() {
        for threads in [1, 4, 16] {
            for budget in [0, 1, 64 * 1024] {
                let (mut stage, mut config, _) = camera_fixture();
                config.frame.viewport = Viewport {
                    width: 96,
                    height: 64,
                };
                config.frame.map = fmn_render::ScreenMap {
                    scale: 8.0,
                    origin: [48.0, 32.0],
                    y_up: true,
                };
                let mut settings = CameraConfig {
                    resolution: (96, 64),
                    background: config.frame.background,
                    ..CameraConfig::default()
                };
                settings.frame.set_shape([12.0, 8.0]).unwrap();
                let camera = Camera::new(settings).unwrap();
                let moving = stage.roots()[0];
                stage.shift(moving, [3.0, 0.0, 0.0]);
                let fixed = stage.add(fmn_library::Cube::new(2.0));
                stage.add_to_scene(fixed).unwrap();
                stage.shift(fixed, [-3.0, 0.0, 0.0]);
                let mut compiler =
                    CameraCompiler::with_projection_cache_budget(config, budget).unwrap();
                // Disable tile reuse so this test observes projection retention
                // through the real raster and conversion path on every edit.
                let mut worker = RenderWorker::with_cache_budgets(0, 0);
                for step in 0..3 {
                    stage.shift(moving, [0.125, 0.125, 0.0]);
                    let prepared = compiler.prepare_with_camera(&stage, &camera).unwrap();
                    assert!(prepared.projection_preparation_stats().is_none());
                    let mut cold = CameraCompiler::new(config).unwrap();
                    let raw = cold
                        .prepare_with_camera(&stage, &camera)
                        .unwrap()
                        .render(1)
                        .unwrap();
                    let layout = fmn_frame::FrameLayout::tight(PixelFormat::Rgba8, 96, 64).unwrap();
                    let mut expected = FrameBuffer::new(layout.clone());
                    convert_into(&raw, &mut expected, 1).unwrap();
                    let mut actual = FrameBuffer::new(layout);
                    actual.plane_mut(0).fill(0xA5);
                    assert!(
                        !worker
                            .render_camera(&prepared, threads, &mut actual)
                            .unwrap()
                    );
                    assert_eq!(actual.as_bytes(), expected.as_bytes());
                    let stats = prepared.projection_preparation_stats().unwrap();
                    assert!(stats.compiled_draws > 0);
                    if step == 0 || budget <= 1 {
                        assert_eq!(stats.reused_draws, 0);
                    } else {
                        assert!(
                            stats.reused_draws > 0,
                            "unchanged native sources must skip compilation"
                        );
                    }
                    assert!(compiler.renderer.retained_camera_projection_bytes() <= budget);
                    assert_eq!(worker.cache.retained_camera_bytes(), 0);
                    if budget <= 1 {
                        assert_eq!(compiler.renderer.retained_camera_projection_bytes(), 0);
                    }
                }
            }
        }
    }

    #[test]
    fn camera_tiles_reuse_within_native_admission_and_convert_every_output_format() {
        for threads in [1, 4, 16] {
            let (_, mut config, _) = camera_fixture();
            config.frame.viewport = Viewport {
                width: 96,
                height: 64,
            };
            config.frame.map = fmn_render::ScreenMap {
                scale: 8.0,
                origin: [48.0, 32.0],
                y_up: true,
            };
            let mut camera_config = CameraConfig {
                resolution: (96, 64),
                background: config.frame.background,
                ..CameraConfig::default()
            };
            camera_config.frame.set_shape([12.0, 8.0]).unwrap();
            let camera = Camera::new(camera_config).unwrap();
            let admitted = camera_cache_budget_bytes(config.frame.viewport);
            assert!(admitted <= 96 * 64 * 8);
            for budget in [0, 1, admitted] {
                let (mut stage, _, _) = camera_fixture();
                let moving = stage.roots()[0];
                stage.shift(moving, [3.0, 0.0, 0.0]);
                let cube = stage.add(fmn_library::Cube::new(2.0));
                stage.add_to_scene(cube).unwrap();
                stage.shift(cube, [-3.0, 0.0, 0.0]);
                let mut compiler = CameraCompiler::new(config).unwrap();
                let mut worker = RenderWorker::with_cache_budgets(0, budget);
                let mut saw_hit = false;
                let mut previous_pixels: Option<Vec<u8>> = None;
                for _ in 0..4 {
                    stage.shift(moving, [0.125, 0.125, 0.0]);
                    let frame = compiler.prepare_with_camera(&stage, &camera).unwrap();
                    let mut fresh = CameraCompiler::new(config).unwrap();
                    let raw = fresh
                        .prepare_with_camera(&stage, &camera)
                        .unwrap()
                        .render(1)
                        .unwrap();
                    for format in [
                        PixelFormat::Rgba8,
                        PixelFormat::Bgra8,
                        PixelFormat::Nv12,
                        PixelFormat::P010,
                    ] {
                        let layout = fmn_frame::FrameLayout::tight(format, 96, 64).unwrap();
                        let mut expected = FrameBuffer::new(layout.clone());
                        convert_into(&raw, &mut expected, 1).unwrap();
                        let mut output = FrameBuffer::new(layout);
                        output.plane_mut(0).fill(0xA5);
                        worker.render_camera(&frame, threads, &mut output).unwrap();
                        assert_eq!(
                            output.as_bytes(),
                            expected.as_bytes(),
                            "camera cache changed {format:?} at {threads} threads, budget {budget}"
                        );
                        assert!(worker.cache.retained_camera_bytes() <= budget);
                        if format == PixelFormat::Rgba8 {
                            saw_hit |= worker.cache.stats().hits != 0;
                            if let Some(previous) = &previous_pixels {
                                assert_ne!(
                                    output.as_bytes(),
                                    previous.as_slice(),
                                    "the animated object must change visible pixels"
                                );
                            }
                            previous_pixels = Some(output.as_bytes().to_vec());
                        }
                    }
                    if threads == 1 {
                        assert_eq!(
                            worker
                                .raster_team
                                .as_ref()
                                .unwrap()
                                .stats()
                                .band_buffer_bytes,
                            0,
                            "inline camera caching must not allocate a second band surface"
                        );
                    }
                }
                assert_eq!(saw_hit, budget == admitted);
                if budget <= 1 {
                    assert_eq!(worker.cache.retained_camera_bytes(), 0);
                }
            }
        }
    }

    #[test]
    fn render_teams_obey_prefix_caps_without_changing_output_pixels() {
        for (engine, aa, eligible) in [
            (
                EngineIdentity::certified(),
                fmn_render::AaPolicy::Adaptive,
                true,
            ),
            (EngineIdentity::fast(), fmn_render::AaPolicy::Adaptive, true),
            (EngineIdentity::fast(), fmn_render::AaPolicy::Ssaa2x, false),
            (EngineIdentity::fast(), fmn_render::AaPolicy::Ssaa4x, false),
        ] {
            for budget in [0, 1, 64 * 1024] {
                let (mut stage, mut config, _) = camera_fixture();
                config.engine = engine;
                config.frame.aa = aa;
                let moving = stage.copy_family(stage.roots()[0]).unwrap();
                stage.get_mut(moving).unwrap().buffer.write_range(
                    "fill_rgba",
                    0,
                    &[1.0, 0.1, 0.2, 0.5].repeat(3),
                );
                stage.add_to_scene(moving).unwrap();
                let mut compiler = VectorFrameCompiler::new(config).unwrap();
                let stages = NativeFrameStages::new(
                    2,
                    NativeCompiler::Vector(Box::new(VectorFrameCompiler::new(config).unwrap())),
                    budget,
                    0,
                    0,
                    YuvConversionPolicy::Scoped,
                );
                let layout = fmn_frame::FrameLayout::tight(PixelFormat::Rgba8, 16, 16).unwrap();
                let mut expected = FrameBuffer::new(layout.clone());
                let mut output = FrameBuffer::new(layout);
                let mut retained_prefix = false;
                for _ in 0..4 {
                    stage.shift(moving, [0.125, 0.0, 0.0]);
                    let frame = compiler.capture(&stage, 0).unwrap();
                    let (raw, _) = frame
                        .render_cached(
                            1,
                            &mut FrameArena::default(),
                            &mut PixelTileCache::with_budgets(0, 0),
                        )
                        .unwrap();
                    convert_into(&raw, &mut expected, 1).unwrap();
                    for (index, worker) in stages.workers.iter().enumerate() {
                        let mut worker = worker.lock().unwrap();
                        worker
                            .render_vector(&frame, if index == 0 { 1 } else { 4 }, &mut output)
                            .unwrap();
                        assert_eq!(output.as_bytes(), expected.as_bytes());
                        let bytes = worker.cache.retained_prefix_bytes();
                        assert!(bytes <= budget);
                        retained_prefix |= bytes != 0;
                    }
                }
                assert_eq!(retained_prefix, eligible && budget == 64 * 1024);
            }
        }
    }

    #[test]
    fn vector_pipeline_reuses_raster_workers_across_frames_and_camera_switches() {
        let (mut stage, config, camera) = camera_fixture();
        let mut compiler = VectorFrameCompiler::new(config).unwrap();
        let mut camera_compiler = CameraCompiler::new(config).unwrap();
        let mut worker = RenderWorker::default();
        let layout = fmn_frame::FrameLayout::tight(PixelFormat::Rgba8, 16, 16).unwrap();
        let mut output = FrameBuffer::new(layout.clone());
        let mut expected = FrameBuffer::new(layout);
        let mob = stage.roots()[0];
        let mut rasterizations = 0;
        for frame_index in 0..24 {
            // Exercise geometry invalidation as well as unchanged-frame hits.
            if frame_index % 3 == 0 {
                stage.shift(mob, [0.125, 0.0, 0.0]);
            }
            let frame = compiler.capture(&stage, 0).unwrap();
            let (raw, _) = frame
                .render_cached(
                    1,
                    &mut FrameArena::default(),
                    &mut PixelTileCache::default(),
                )
                .unwrap();
            convert_into(&raw, &mut expected, 1).unwrap();
            worker.render_vector(&frame, 4, &mut output).unwrap();
            rasterizations += 1;
            assert_eq!(output.as_bytes(), expected.as_bytes());
            assert_eq!(
                worker.raster_team.as_ref().unwrap().stats().workers_spawned,
                4
            );
            if frame_index % 5 == 0 {
                let camera_frame = camera_compiler
                    .prepare_with_camera(&stage, &camera)
                    .unwrap();
                worker.render_camera(&camera_frame, 4, &mut output).unwrap();
                worker.render_vector(&frame, 4, &mut output).unwrap();
                rasterizations += 2;
                assert_eq!(output.as_bytes(), expected.as_bytes());
                assert_eq!(
                    worker.raster_team.as_ref().unwrap().stats().workers_spawned,
                    4
                );
            }
            assert_eq!(
                worker
                    .raster_team
                    .as_ref()
                    .unwrap()
                    .stats()
                    .frames_completed,
                rasterizations,
            );
        }
        let final_frame = compiler.capture(&stage, 0).unwrap();
        worker.render_vector(&final_frame, 1, &mut output).unwrap();
        assert_eq!(
            worker.raster_team.as_ref().unwrap().stats().workers_spawned,
            0
        );
        assert_eq!(output.as_bytes(), expected.as_bytes());
    }

    #[test]
    fn failed_vector_conversion_discards_pixels_without_restarting_the_team() {
        let (stage, config, _) = camera_fixture();
        let mut compiler = VectorFrameCompiler::new(config).unwrap();
        let frame = compiler.capture(&stage, 0).unwrap();
        let mut worker = RenderWorker::default();
        let mut output =
            FrameBuffer::new(fmn_frame::FrameLayout::tight(PixelFormat::Rgba8, 16, 16).unwrap());
        worker.render_vector(&frame, 4, &mut output).unwrap();
        let expected = output.as_bytes().to_vec();
        let first_serial = worker.spare.as_ref().unwrap().1;
        let first_raster = worker.spare.as_ref().unwrap().0.as_bytes().as_ptr();
        let first_stats = worker.raster_team.as_ref().unwrap().stats();

        assert!(matches!(
            worker.render_vector(&frame, 0, &mut output),
            Err(NativeFrameError::Renderer(
                RetainedFrameRendererError::InvalidThreads
            ))
        ));
        assert_eq!(output.as_bytes(), expected);
        assert_eq!(worker.spare.as_ref().unwrap().1, first_serial);
        assert_eq!(
            worker.spare.as_ref().unwrap().0.as_bytes().as_ptr(),
            first_raster
        );
        assert_eq!(worker.raster_team.as_ref().unwrap().stats(), first_stats);

        let mut wrong_size =
            FrameBuffer::new(fmn_frame::FrameLayout::tight(PixelFormat::Rgba8, 8, 8).unwrap());
        assert!(matches!(
            worker.render_vector(&frame, 4, &mut wrong_size),
            Err(NativeFrameError::Frame(FrameError::DimensionMismatch))
        ));
        assert!(worker.spare.is_none());
        // Rasterization succeeded, but its converted output could not be
        // published. Recovery restores cache hits into a fresh raw surface.
        assert_ne!(Some(worker.cache.serial()), first_serial);
        output.plane_mut(0).fill(0xA5);
        worker.render_vector(&frame, 4, &mut output).unwrap();
        assert_eq!(output.as_bytes(), expected);
        assert!(worker.spare.is_some());
        let stats = worker.raster_team.as_ref().unwrap().stats();
        assert_eq!(stats.workers_spawned, first_stats.workers_spawned);
        assert_eq!(stats.frames_completed, first_stats.frames_completed + 2);
        assert_eq!(stats.band_buffer_bytes, first_stats.band_buffer_bytes);
    }

    #[test]
    fn preparation_inputs_never_carry_owner_thread_callbacks() {
        fn send<T: Send + 'static>() {}
        fn sync<T: Sync>() {}
        send::<NativeFrameJob>();
        send::<PreparedFrameJob>();
        send::<NativeCompiler>();
        sync::<NativeFrameStages>();
    }
}
