//! Reusable retained CPU-frame composition for native front doors.
//!
//! Lumen owns the synchronization, binning, frame-job, arena, and tile-cache
//! sequence. CLI, Studio, WASM, and Python adapters decide where the returned
//! raw frame goes; none of them should copy this orchestration or grow a second
//! semantic renderer.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use fmn_core::color::LinearRgba;
use fmn_core::types::Vec3;
use fmn_frame::{FrameBuffer, FrameError};
use fmn_mobject::record::StorageIdentity;
use fmn_mobject::{
    DrawItem, DrawPlan, Entry, ImageResource, Mob, Placement, ProgramKind, RenderPrimitive, Stage,
    Uniforms,
};

use crate::cache::CameraSourceRuns;
use crate::plan::PlanIdentity;
use crate::three_d::{
    CameraBandLayout, CameraProjectionCache, CameraProjectionStats, CloudDot,
    PreparedThreeDProjection, ThreeDPreparationLimits, same_projection_camera,
};
use crate::vector_frame::RetainedVectorFrame;
use crate::{
    AllocStats, Binning, BinningError, CachedRenderError, CachedRenderStats, Camera,
    EngineIdentity, FrameArena, FrameConfig, FrameJobError, MonoTable, MonoTableError,
    PixelTileCache, RasterTeam, RasterTeamStats, RenderPlan, SurfaceDraw, SurfaceMaterial,
    SurfaceMesh, SurfaceVertex, SyncError, ThreeDDraw, ThreeDError, Tiling, TrueDotDraw,
    VectorDraw,
};

/// Immutable policy for one retained CPU renderer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RetainedFrameRendererConfig {
    /// Viewport, mapping, background, and AA policy.
    pub frame: FrameConfig,
    /// Two-level tile geometry.
    pub tiling: Tiling,
    /// Certified-CPU or fast-CPU identity.
    pub engine: EngineIdentity,
    /// Fixed worker-team width selected by the composition root.
    pub threads: usize,
}

/// World-resource work performed by one camera preparation attempt.
///
/// These counts describe surface/image meshes and dot-cloud record conversion,
/// before camera projection or tile rasterization. Reused resources are shared
/// immutably with earlier captures; they are not reconstructed or deep-cloned.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CameraPreparationStats {
    /// Surface and image meshes constructed from authoritative records.
    pub meshes_built: usize,
    /// Surface and image meshes shared from the preceding source capture.
    pub meshes_reused: usize,
    /// Dot-cloud row buffers constructed from authoritative records.
    pub dot_clouds_built: usize,
    /// Dot-cloud row buffers shared from the preceding source capture.
    pub dot_clouds_reused: usize,
    /// Rows converted into newly constructed dot-cloud buffers.
    pub dot_rows_built: usize,
    /// Rows retained without record conversion or a deep buffer copy.
    pub dot_rows_reused: usize,
}

/// Construction or frame-preparation failure at the shared Lumen boundary.
#[derive(Debug)]
pub enum RetainedFrameRendererError {
    /// A renderer cannot execute with an empty worker team.
    InvalidThreads,
    /// A persistent raster worker panicked. All workers reached the frame
    /// boundary, and incomplete band buffers were not published.
    RasterWorkerPanicked,
    /// The configured raw-frame layout is invalid.
    Layout(FrameError),
    /// Retained-plan synchronization failed.
    Sync(SyncError),
    /// Monotone fill-table preparation failed.
    Mono(MonoTableError),
    /// Tile binning or painter-safe pruning failed.
    Binning(BinningError),
    /// The selected CPU frame job could not be prepared.
    Prepare(FrameJobError),
    /// Rasterization or retained-cache publication failed.
    Render(CachedRenderError),
    /// An affine-only capture encountered camera-bound content.
    CameraRequired {
        /// First renderer program requiring the camera route.
        program: ProgramKind,
    },
    /// Arena record data did not match its durable renderer metadata.
    InvalidPrimitive {
        /// Offending arena handle.
        mob: Mob,
        /// Stable refusal reason.
        reason: &'static str,
    },
    /// Camera-route staging storage could not be reserved atomically.
    AllocationFailed {
        /// Named staging table.
        resource: &'static str,
        /// Exact row count requested.
        requested: usize,
    },
    /// The mixed painter sequence disagreed with the retained vector table.
    VectorPlanMismatch,
    /// Camera-bound preparation rejected a surface/vector/dot command.
    ThreeD(ThreeDError),
    /// Camera-bound rasterization rejected the destination or worker team.
    ThreeDFrame(FrameError),
}

impl fmt::Display for RetainedFrameRendererError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidThreads => {
                f.write_str("retained CPU rendering requires at least one thread")
            }
            Self::RasterWorkerPanicked => f.write_str("persistent CPU raster worker panicked"),
            Self::Layout(error) => error.fmt(f),
            Self::Sync(error) => error.fmt(f),
            Self::Mono(error) => error.fmt(f),
            Self::Binning(error) => error.fmt(f),
            Self::Prepare(error) => error.fmt(f),
            Self::Render(error) => error.fmt(f),
            Self::CameraRequired { program } => write!(
                f,
                "{program:?} content requires RetainedFrameRenderer::render_with_camera"
            ),
            Self::InvalidPrimitive { mob, reason } => {
                write!(f, "invalid retained primitive for {mob:?}: {reason}")
            }
            Self::AllocationFailed {
                resource,
                requested,
            } => write!(
                f,
                "retained camera route could not reserve {requested} {resource} rows"
            ),
            Self::VectorPlanMismatch => {
                f.write_str("mixed painter sequence does not match retained vector instances")
            }
            Self::ThreeD(error) => error.fmt(f),
            Self::ThreeDFrame(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for RetainedFrameRendererError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidThreads | Self::RasterWorkerPanicked => None,
            Self::Layout(error) => Some(error),
            Self::Sync(error) => Some(error),
            Self::Mono(error) => Some(error),
            Self::Binning(error) => Some(error),
            Self::Prepare(error) => Some(error),
            Self::Render(error) => Some(error),
            Self::CameraRequired { .. }
            | Self::InvalidPrimitive { .. }
            | Self::AllocationFailed { .. }
            | Self::VectorPlanMismatch => None,
            Self::ThreeD(error) => Some(error),
            Self::ThreeDFrame(error) => Some(error),
        }
    }
}

impl From<FrameError> for RetainedFrameRendererError {
    fn from(error: FrameError) -> Self {
        Self::Layout(error)
    }
}
impl From<SyncError> for RetainedFrameRendererError {
    fn from(error: SyncError) -> Self {
        Self::Sync(error)
    }
}
impl From<MonoTableError> for RetainedFrameRendererError {
    fn from(error: MonoTableError) -> Self {
        Self::Mono(error)
    }
}
impl From<BinningError> for RetainedFrameRendererError {
    fn from(error: BinningError) -> Self {
        Self::Binning(error)
    }
}
impl From<FrameJobError> for RetainedFrameRendererError {
    fn from(error: FrameJobError) -> Self {
        Self::Prepare(error)
    }
}
impl From<CachedRenderError> for RetainedFrameRendererError {
    fn from(error: CachedRenderError) -> Self {
        Self::Render(error)
    }
}

/// Lumen state retained across immutable scene captures.
///
/// The first frame sizes the compiled plan, bump arena, and pixel cache. Later
/// frames synchronize only changed Marionette revisions and restore unchanged
/// tiles byte-for-byte before rasterizing dirty work.
#[derive(Debug)]
pub struct RetainedFrameRenderer {
    config: RetainedFrameRendererConfig,
    // Camera output may keep its baseline tiles while planar captures use
    // standard-mode calibration. No additional renderer or surface is owned.
    camera_tiling: Option<Tiling>,
    plan: RenderPlan,
    mono: MonoTable,
    binning: Binning,
    arena: FrameArena,
    cache: PixelTileCache,
    frame: FrameBuffer,
    /// Lazily started once, then shared by every changing planar frame. A
    /// multithreaded team retains one additional tight RGBA16F band surface;
    /// composition roots must include its eight bytes per pixel in admission.
    raster_team: Option<RasterTeam>,
    /// Serial of the last successful planar render. Camera rasters and
    /// background changes clear it so the next planar frame restores tiles.
    last_cache_serial: Option<u64>,
    scratch_draw_items: Vec<DrawItem>,
    camera_scene: Option<CachedCameraScene>,
    camera_preparation_stats: CameraPreparationStats,
    // Frozen frames share only this bounded projected-resource cache, never
    // preceding scene captures. The ordinary in-flight budget owns their input.
    camera_projection_cache: Arc<CameraProjectionCache>,
    camera_plan: Option<Arc<RenderPlan>>,
    camera_projection: Option<PreparedCameraFrame>,
    // Identity of the successful camera raster currently in `frame`, not the
    // last prepared job. A weak key adds no framebuffer or geometry ownership
    // and cannot alias a subsequently recycled projection allocation.
    camera_pixels: Weak<CameraProjection>,
    last_camera_frame_reused: bool,
    /// Identity of the successful planar pixels currently in `frame`.
    /// A tile-hit count cannot supply this proof: removing a draw can empty
    /// a tile without producing a cache miss, and a camera render overwrites
    /// the same surface while retaining the older planar tile cache.
    planar_pixels: Option<(PlanIdentity, u64, FrameConfig)>,
    last_frame_reused: bool,
}

impl RetainedFrameRenderer {
    /// Default accounted storage for reusable camera projection resources.
    ///
    /// This is additional to tile pixels and active capture storage. Native
    /// composition roots must explicitly admit it or set a zero allowance.
    pub const DEFAULT_CAMERA_PROJECTION_BUDGET_BYTES: usize = 64 * 1024 * 1024;

    /// Construct an empty retained renderer for the declared CPU policy.
    ///
    /// # Errors
    /// Refuses zero threads, invalid frame geometry, or an unrepresentable raw
    /// frame layout. Annex identities are rejected by the first render through
    /// the ordinary typed [`FrameJobError::UnsupportedEngine`] boundary.
    pub fn new(config: RetainedFrameRendererConfig) -> Result<Self, RetainedFrameRendererError> {
        if config.threads == 0 {
            return Err(RetainedFrameRendererError::InvalidThreads);
        }
        let frame = FrameBuffer::new(config.frame.layout()?);
        Ok(Self {
            config,
            camera_tiling: None,
            plan: RenderPlan::new(),
            mono: MonoTable::default(),
            binning: Binning::default(),
            arena: FrameArena::new(),
            cache: PixelTileCache::new(),
            frame,
            raster_team: None,
            last_cache_serial: None,
            scratch_draw_items: Vec::new(),
            camera_scene: None,
            camera_preparation_stats: CameraPreparationStats::default(),
            camera_projection_cache: Arc::new(CameraProjectionCache::new(
                Self::DEFAULT_CAMERA_PROJECTION_BUDGET_BYTES,
            )),
            camera_plan: None,
            camera_projection: None,
            camera_pixels: Weak::new(),
            last_camera_frame_reused: false,
            planar_pixels: None,
            last_frame_reused: false,
        })
    }

    /// Use separate tile geometry for camera-bound rendering.
    ///
    /// Planar rendering keeps the configuration's tiles. Composition roots
    /// can therefore apply planar-only calibration without changing camera
    /// output. Existing frozen camera captures retain their original geometry.
    /// Repeating the effective value preserves projection and pixel reuse.
    pub fn set_camera_tiling(&mut self, tiling: Tiling) {
        let changed = self.camera_tiling() != tiling;
        self.camera_tiling = Some(tiling);
        if changed {
            self.camera_projection = None;
            self.camera_pixels = Weak::new();
            self.last_camera_frame_reused = false;
            self.last_frame_reused = false;
        }
    }

    /// Effective camera tile geometry; the constructor's tiles are the default.
    #[must_use]
    pub const fn camera_tiling(&self) -> Tiling {
        match self.camera_tiling {
            Some(tiling) => tiling,
            None => self.config.tiling,
        }
    }

    /// Bound accounted camera tile pixels, keys and entry storage.
    ///
    /// A zero budget disables tile reuse; the renderer's independent whole-frame
    /// proof remains available after a successful raster. Route changes release
    /// the opposite cache rather than retaining two pixel-cache surfaces.
    pub fn set_camera_cache_budget_bytes(&mut self, max_bytes: usize) {
        self.cache.set_camera_budget_bytes(max_bytes);
        self.camera_pixels = Weak::new();
        self.last_camera_frame_reused = false;
        self.last_frame_reused = false;
    }

    /// Bound accounted retained camera projection resources.
    ///
    /// This allowance is separate from the pixel-tile budget and from the
    /// immutable resources owned by active captures. Zero uses ordinary cold
    /// projection compilation. Changing the policy retires the renderer's
    /// whole-projection shortcut; already frozen frames remain valid.
    pub fn set_camera_projection_cache_budget_bytes(&mut self, max_bytes: usize) {
        self.camera_projection_cache.set_budget(max_bytes);
        self.camera_projection = None;
        self.camera_pixels = Weak::new();
        self.last_camera_frame_reused = false;
        self.last_frame_reused = false;
    }

    /// Accounted storage currently retained by the shared camera projection cache.
    #[must_use]
    pub fn retained_camera_projection_bytes(&self) -> usize {
        self.camera_projection_cache.retained_bytes()
    }

    /// Replace the planar route's background. Cached tiles hold composited
    /// background pixels, so a change discards them; an unchanged background
    /// keeps every cache hit.
    pub fn set_background(&mut self, background: LinearRgba) {
        if self.config.frame.background != background {
            self.config.frame.background = background;
            self.cache.clear();
            self.last_cache_serial = None;
            self.planar_pixels = None;
            self.last_frame_reused = false;
        }
    }

    /// Synchronize one immutable stage and rasterize its retained raw frame.
    ///
    /// When the synchronized plan, camera revision and frame policy are those
    /// of the preceding successful planar render, the retained frame already
    /// holds the result and is published without rasterizing again.
    ///
    /// `camera_revision` is independent of frame sequence. A fixed 2D camera
    /// therefore passes zero on every call and preserves cache hits.
    pub fn render(
        &mut self,
        stage: &Stage,
        camera_revision: u64,
    ) -> Result<CachedRenderStats, RetainedFrameRendererError> {
        self.last_camera_frame_reused = false;
        self.last_frame_reused = false;
        self.camera_preparation_stats = CameraPreparationStats::default();
        // Retire the successful surface before any fallible preparation or
        // write. An error must not leave a reuse assertion for partial pixels.
        let previous_pixels = self.planar_pixels.take();
        stage.draw_plan_into(&mut self.scratch_draw_items);
        if let Some(item) = self
            .scratch_draw_items
            .iter()
            .find(|item| item.key.program != ProgramKind::Vector)
        {
            return Err(RetainedFrameRendererError::CameraRequired {
                program: item.key.program,
            });
        }
        self.camera_pixels = Weak::new();
        self.camera_scene = None;
        self.camera_projection_cache.clear();
        self.camera_plan = None;
        self.camera_projection = None;
        self.plan.sync(stage, camera_revision)?;
        let pixels = (self.plan.identity(), camera_revision, self.config.frame);
        if previous_pixels == Some(pixels) {
            // `frame` still holds the successful raster of this exact plan
            // identity, camera revision and frame policy: nothing else writes
            // it, and the camera route, background changes and failures all
            // retire `planar_pixels`. Rasterizing again would only rebuild the
            // same pixels tile by tile (a static `wait()` paid that walk on
            // every frame), so publish the retained frame as the camera route
            // already does for identical captures. The tile cache and its
            // serial are untouched, so the next changed frame still resumes
            // from them.
            // No FrameJob is constructed on this path, so start its empty
            // arena frame here. Otherwise the per-frame ledger still reports
            // the preceding raster's allocations. Keep every backing buffer
            // and worker slot for the next frame that actually needs them.
            self.arena.begin_frame();
            self.last_frame_reused = true;
            self.planar_pixels = Some(pixels);
            return Ok(self.reused_frame_stats());
        }
        self.mono
            .rebuild_in_place(&self.plan, self.config.frame.map)?;
        if !self.binning.matches_plan(&self.plan)
            || self.binning.viewport() != self.config.frame.viewport
            || self.binning.tiling() != self.config.tiling
            || self.binning.map() != self.config.frame.map
        {
            self.binning.rebuild_in_place(
                &self.plan,
                self.config.frame.viewport,
                self.config.tiling,
                self.config.frame.map,
            )?;
            self.binning.prune_occluded(&self.plan)?;
        }
        if self.raster_team.is_none() {
            self.raster_team = Some(RasterTeam::new(self.config.threads)?);
        }
        let stats = self
            .raster_team
            .as_mut()
            .expect("raster team initialized above")
            .render_retained(
                RetainedVectorFrame {
                    plan: &mut self.plan,
                    mono: &mut self.mono,
                    binning: &mut self.binning,
                    config: self.config,
                    camera_revision,
                },
                &mut self.arena,
                &mut self.cache,
                &mut self.frame,
                self.last_cache_serial,
            )?;
        self.last_cache_serial = Some(self.cache.serial());
        self.last_frame_reused = previous_pixels == Some(pixels);
        self.planar_pixels = Some(pixels);
        Ok(stats)
    }

    /// Work evidence for a planar frame published from the retained raster.
    ///
    /// The tile cache still holds the counts of the raster that produced
    /// these pixels, which had the same plan identity and therefore the same
    /// binning. Every tile with commands is reused and none was rasterized
    /// (the [`crate::CacheStats`] contract for a frame that changed nothing),
    /// so no coverage or sampling work is reported.
    fn reused_frame_stats(&self) -> CachedRenderStats {
        let rasterized = self.cache.stats();
        CachedRenderStats {
            cache: crate::CacheStats {
                hits: rasterized.hits + rasterized.misses + rasterized.poisoned,
                misses: 0,
                poisoned: 0,
                empty: rasterized.empty,
            },
            prefix: crate::PrefixCacheStats::default(),
            raster: crate::AaStats::default(),
        }
    }

    /// Synchronize vector records, retain camera-bound surface/dot commands,
    /// and rasterize their one shared painter sequence through [`crate::ThreeDJob`].
    ///
    /// Surface topology comes only from [`RenderPrimitive`]; record counts are
    /// never factorized or guessed. The 2D retained plan remains the sole owner
    /// of vector geometry, so this route does not create a second path compiler.
    /// Identical consecutive captures reuse the completed pixels in place.
    /// Synchronization still runs, including conservative writable-view checks.
    pub fn render_with_camera(
        &mut self,
        stage: &Stage,
        camera: &Camera,
    ) -> Result<(), RetainedFrameRendererError> {
        self.last_camera_frame_reused = false;
        self.last_frame_reused = false;
        self.planar_pixels = None;
        // The camera raster replaces the planar surface. A later planar frame
        // must restore retained tiles instead of trusting this serial.
        self.last_cache_serial = None;
        let prepared = self.prepare_with_camera(stage, camera)?;
        if self
            .camera_pixels
            .upgrade()
            .is_some_and(|previous| Arc::ptr_eq(&previous, &prepared.projection))
        {
            self.last_camera_frame_reused = true;
            self.last_frame_reused = true;
            return Ok(());
        }
        // A failed raster may have partially written the destination. Never
        // leave a success key installed across a fallible write.
        self.camera_pixels = Weak::new();
        if self.raster_team.is_none() {
            self.raster_team = Some(RasterTeam::new(self.config.threads)?);
        }
        prepared.render_cached_into_with_team(
            self.raster_team
                .as_mut()
                .expect("raster team initialized above"),
            &mut self.cache,
            &mut self.frame,
        )?;
        self.camera_pixels = Arc::downgrade(&prepared.projection);
        Ok(())
    }

    /// Whether the most recent render call reused a complete camera frame
    /// without rasterization. Preparation alone does not change this flag.
    #[must_use]
    pub const fn last_camera_frame_reused(&self) -> bool {
        self.last_camera_frame_reused
    }

    /// Whether the last successful render has exactly the preceding render's
    /// raw pixels. Both routes synchronize authoritative records first,
    /// including live writable views. Route changes, failures and background
    /// changes retire the proof. Consumers may reuse deterministic conversions
    /// of these pixels, but must still publish each frame and its timestamp.
    #[must_use]
    pub const fn last_frame_reused(&self) -> bool {
        self.last_frame_reused
    }

    /// Freeze a camera-bound frame for worker-owned rasterization.
    ///
    /// Call on the live Stage's owner after its capture barrier. Geometry,
    /// painter order, uniforms, image resources, and camera state are captured
    /// now; subsequent edits and scene teardown cannot affect the job. No
    /// arena, callback, or Python proxy is transferred. Rasterization shares
    /// the implementation used by [`Self::render_with_camera`].
    ///
    /// Acquire a runtime source permit BEFORE this call so frozen geometry is
    /// included in the bounded frame count.
    ///
    /// # Errors
    /// Returns the same record/topology validation errors as the synchronous
    /// route. Projection is prepared on the first raster worker so capture can
    /// overlap earlier frames; subsequent captures and replays share it.
    pub fn prepare_with_camera(
        &mut self,
        stage: &Stage,
        camera: &Camera,
    ) -> Result<PreparedCameraFrame, RetainedFrameRendererError> {
        crate::three_d::validate_cpu_identity(self.config.engine)
            .map_err(RetainedFrameRendererError::ThreeD)?;
        let scene = self.prepare_camera_scene(stage, camera)?;
        if !self
            .camera_plan
            .as_ref()
            .is_some_and(|plan| same_camera_plan(plan, &self.plan))
        {
            self.camera_plan = Some(Arc::new(self.plan.clone()));
        }
        let plan = Arc::clone(self.camera_plan.as_ref().expect("published camera plan"));
        let tiling = self.camera_tiling();
        if let Some(previous) = &self.camera_projection
            && Arc::ptr_eq(&previous.scene, &scene)
            && Arc::ptr_eq(&previous.plan, &plan)
            && previous.projection.tiling == tiling
            && previous.projection.identity == self.config.engine
            && same_projection_camera(&previous.projection.camera, camera)
        {
            return Ok(previous.clone());
        }
        self.camera_projection = None;
        let prepared = PreparedCameraFrame {
            plan,
            scene,
            projection: Arc::new(CameraProjection {
                camera: camera.clone(),
                identity: self.config.engine,
                tiling,
                cache: Arc::clone(&self.camera_projection_cache),
                prepared: Mutex::new(None),
            }),
        };
        // Retain only the most recent projection. Older captures remain alive
        // solely while callers hold their bounded in-flight frame permits.
        self.camera_projection = Some(prepared.clone());
        Ok(prepared)
    }

    fn prepare_camera_scene(
        &mut self,
        stage: &Stage,
        camera: &Camera,
    ) -> Result<Arc<PreparedCameraScene>, RetainedFrameRendererError> {
        self.camera_preparation_stats = CameraPreparationStats::default();
        // Always synchronize the authoritative plan, including its latest
        // revision diagnostics. Camera motion does not change world geometry.
        self.plan.sync(stage, camera.revision())?;
        let draw_plan = stage.draw_plan();
        if let Some(cached) = &self.camera_scene
            && cached.matches(stage, &draw_plan)
        {
            for resource in cached.scene.world.iter().flatten() {
                self.camera_preparation_stats.observe(resource, true);
            }
            return Ok(Arc::clone(&cached.scene));
        }
        let mut entries = camera_scene_entries(stage, &draw_plan, self.camera_scene.as_ref())?;
        let (scene, stats) = prepare_camera_scene(&mut self.plan, stage, &draw_plan, &mut entries)?;
        let scene = Arc::new(scene);
        self.plan.commit_image_frame(scene.images.clone());
        self.camera_scene = Some(CachedCameraScene {
            entries,
            scene: Arc::clone(&scene),
        });
        self.camera_preparation_stats = stats;
        Ok(scene)
    }

    /// Current raw linear-light RGBA16F frame.
    #[must_use]
    pub const fn frame(&self) -> &FrameBuffer {
        &self.frame
    }
    /// Declared renderer policy, including the journaled engine identity.
    #[must_use]
    pub const fn config(&self) -> RetainedFrameRendererConfig {
        self.config
    }
    /// Retained compiled plan for diagnostics and overlays.
    #[must_use]
    pub const fn plan(&self) -> &RenderPlan {
        &self.plan
    }
    /// Retained pixel cache for diagnostics and profiling.
    #[must_use]
    pub const fn cache(&self) -> &PixelTileCache {
        &self.cache
    }

    /// World-resource work from the latest camera preparation attempt.
    ///
    /// Whole-scene hits count their resources as reused for this call. The
    /// counters are zero before any capture, after failed preparation, and
    /// after entering the planar route. Rasterization does not change them.
    #[must_use]
    pub const fn camera_preparation_stats(&self) -> CameraPreparationStats {
        self.camera_preparation_stats
    }

    /// The PG-6 per-frame allocation ledger for the most recent 2D frame.
    #[must_use]
    pub fn allocation_stats(&self) -> AllocStats {
        self.arena.stats()
    }

    /// Persistent planar/camera workers and their retained band storage.
    ///
    /// Unchanged frames reuse the complete raster and do not dispatch work, so
    /// `frames_completed` counts successful rasterizations rather than emitted
    /// frames. Before the first raster every counter is zero. Single-
    /// thread and browser renders keep the inline path with no band surface.
    #[must_use]
    pub fn raster_team_stats(&self) -> RasterTeamStats {
        self.raster_team
            .as_ref()
            .map_or_else(RasterTeamStats::default, RasterTeam::stats)
    }
}

/// Owned immutable Lumen input suitable for native frame-stage overlap.
///
/// Contains no `Stage`, record views, or frame-clock callbacks. It can be moved
/// to a worker or replayed with different worker counts using identical
/// camera projection, texture sampling, lighting, and painter order.
#[derive(Debug, Clone)]
pub struct PreparedCameraFrame {
    plan: Arc<RenderPlan>,
    scene: Arc<PreparedCameraScene>,
    projection: Arc<CameraProjection>,
}

impl PreparedCameraFrame {
    /// CPU compositing policy captured with the geometry and camera.
    #[must_use]
    pub fn engine_identity(&self) -> EngineIdentity {
        self.projection.identity
    }

    /// Whether two captures share the complete immutable raster input.
    ///
    /// A true result permits reusing a successful raw frame, regardless of
    /// worker count. A false result is conservative, not proof of different
    /// pixels. The identity is process-local and must not be serialized or
    /// substituted for a provenance hash. It includes scene resources and
    /// every camera value checked by the ordinary preparation cache.
    #[must_use]
    pub fn same_capture(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.projection, &other.projection)
    }

    /// Work performed by this projection's one lazy initialization.
    ///
    /// Returns none before the projection has been prepared successfully.
    /// Captures sharing that projection and later replays observe the same
    /// initialization counts; this is not a per-raster work counter.
    #[must_use]
    pub fn projection_preparation_stats(&self) -> Option<CameraProjectionStats> {
        self.projection
            .prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|projection| projection.preparation_stats())
    }

    /// Frozen raw linear-light RGBA16F layout.
    ///
    /// # Errors
    /// Refuses an unrepresentable framebuffer layout.
    pub fn layout(&self) -> Result<fmn_frame::FrameLayout, FrameError> {
        fmn_frame::FrameLayout::tight(
            fmn_frame::PixelFormat::Rgba16F,
            self.projection.camera.pixel_width(),
            self.projection.camera.pixel_height(),
        )
    }

    /// Rasterize on the receiving worker into an existing raw frame.
    ///
    /// # Errors
    /// Refuses invalid destination geometry, empty teams, and native renderer
    /// preparation errors. Does not publish an output artifact.
    pub fn render_into(
        &self,
        threads: usize,
        frame: &mut FrameBuffer,
    ) -> Result<(), RetainedFrameRendererError> {
        if threads == 0 {
            return Err(RetainedFrameRendererError::InvalidThreads);
        }
        let draws = camera_draws(&self.plan, &self.scene)?;
        self.projection
            .get_or_prepare(&draws, &self.scene.sources)
            .and_then(|projection| projection.bind(&self.projection.camera, &draws))
            .map_err(RetainedFrameRendererError::ThreeD)?
            .render_into(threads, frame)
            .map_err(RetainedFrameRendererError::ThreeDFrame)
    }

    /// Rasterize through a persistent CPU team, sharing workers and owned
    /// bands with planar frames. Worker failure leaves the destination intact.
    ///
    /// # Errors
    /// Refuses invalid destinations and camera preparation, and reports worker
    /// panic after every worker has released its immutable input.
    pub fn render_into_with_team(
        &self,
        team: &mut RasterTeam,
        frame: &mut FrameBuffer,
    ) -> Result<(), RetainedFrameRendererError> {
        team.render_camera(self, frame)
    }

    /// Rasterize with exact camera tiles in the caller's shared pixel cache.
    ///
    /// Unchanged complete tiles bypass projection shading, depth and AA work.
    /// Their keys contain the ordered immutable sources and the full camera
    /// closure. Camera and planar routes release each other's cache storage.
    /// One worker uses the direct tile loop without an owned band surface.
    /// The returned cache counters report camera tile work; the planar prefix
    /// and AA counters are zero on this route.
    ///
    /// # Errors
    /// As [Self::render_into_with_team]. Cache entries publish only after a
    /// successful frame. Multithreaded worker failure leaves the destination
    /// intact; an inline panic may leave partial destination pixels, as on the
    /// ordinary direct raster path, but never publishes partial cache state.
    pub fn render_cached_into_with_team(
        &self,
        team: &mut RasterTeam,
        cache: &mut PixelTileCache,
        frame: &mut FrameBuffer,
    ) -> Result<CachedRenderStats, RetainedFrameRendererError> {
        team.render_camera_cached(self, cache, frame)
    }

    pub(crate) fn prepare_owned_bands(
        &self,
        threads: usize,
        destination: &FrameBuffer,
    ) -> Result<PreparedCameraBands, RetainedFrameRendererError> {
        // A warm projection needs no temporary draw or material-binding rows.
        // Borrow its texture pixels directly from the immutable capture.
        let cached = self
            .projection
            .prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(Arc::clone);
        let projection = if let Some(projection) = cached {
            projection
        } else {
            let draws = camera_draws(&self.plan, &self.scene)?;
            self.projection
                .get_or_prepare(&draws, &self.scene.sources)
                .map_err(RetainedFrameRendererError::ThreeD)?
        };
        let layout = projection
            .prepare_owned_bands(threads, destination)
            .map_err(RetainedFrameRendererError::ThreeDFrame)?;
        Ok(PreparedCameraBands {
            frame: self.clone(),
            projection,
            layout,
        })
    }

    /// Rasterize into a new worker-owned raw frame.
    ///
    /// # Errors
    /// Refuses empty teams before allocation and propagates layout/raster errors.
    pub fn render(&self, threads: usize) -> Result<FrameBuffer, RetainedFrameRendererError> {
        if threads == 0 {
            return Err(RetainedFrameRendererError::InvalidThreads);
        }
        let mut frame = FrameBuffer::new(self.layout()?);
        self.render_into(threads, &mut frame)?;
        Ok(frame)
    }
}

/// An immutable camera generation plus admitted scratch. Workers borrow
/// texture pixels directly from this capture's owned image table.
#[derive(Debug)]
pub(crate) struct PreparedCameraBands {
    frame: PreparedCameraFrame,
    projection: Arc<PreparedThreeDProjection>,
    pub(crate) layout: CameraBandLayout,
}

impl PreparedCameraBands {
    fn material(&self, index: usize) -> crate::TextureMaterial<'_> {
        let scene = &self.frame.scene;
        let command = scene
            .sources
            .command_index(index)
            .expect("projected material has a source command");
        scene
            .texture_material(&scene.commands[command])
            .expect("camera preparation validated every material")
            .expect("only texture shaders resolve a material")
    }

    pub(crate) fn prepare_cache(
        &self,
        cache: &mut PixelTileCache,
    ) -> Result<(), RetainedFrameRendererError> {
        cache
            .prepare_camera_frame(&self.projection, &self.frame.scene.sources)
            .map_err(CachedRenderError::from)?;
        Ok(())
    }

    pub(crate) fn raster(
        &self,
        bands: &[Mutex<Vec<u8>>],
        next: &std::sync::atomic::AtomicUsize,
        cache: Option<&PixelTileCache>,
    ) {
        self.projection
            .render_owned_bands(bands, next, self.layout.stride, cache, |index| {
                self.material(index)
            });
    }

    pub(crate) fn raster_direct(&self, destination: &mut FrameBuffer, cache: &PixelTileCache) {
        self.projection
            .render_cached_into(destination, cache, |index| self.material(index));
    }
}

/// One lazily prepared immutable projection, shared by identical captures.
/// Initialization runs on the first raster worker, retaining native stage
/// overlap. Serialize only that first preparation and publish only success so
/// transient allocation failures remain retryable. The returned job owns its
/// shared rows; it never holds this initialization lock while rasterizing.
#[derive(Debug)]
struct CameraProjection {
    camera: Camera,
    identity: EngineIdentity,
    tiling: Tiling,
    cache: Arc<CameraProjectionCache>,
    prepared: Mutex<Option<Arc<PreparedThreeDProjection>>>,
}

impl CameraProjection {
    fn get_or_prepare(
        &self,
        draws: &[ThreeDDraw<'_>],
        sources: &CameraSourceRuns,
    ) -> Result<Arc<PreparedThreeDProjection>, ThreeDError> {
        let mut prepared = self.prepared.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(projection) = &*prepared {
            return Ok(Arc::clone(projection));
        }
        let projection = Arc::new(
            PreparedThreeDProjection::prepare_retained(
                &self.camera,
                draws,
                sources,
                self.tiling,
                ThreeDPreparationLimits::default(),
                &self.cache,
            )?
            .with_identity(self.identity)?,
        );
        *prepared = Some(Arc::clone(&projection));
        Ok(projection)
    }
}

#[derive(Debug)]
struct PreparedCameraScene {
    images: crate::ImageTable,
    // One optional owner per draw-plan source, rather than a deep copy of all
    // meshes/dot rows whenever any other source changes. Vectors remain in
    // the retained plan and therefore need no second world-geometry owner.
    world: Vec<Option<Arc<CameraWorldResource>>>,
    // One command and source run per nonempty object. Projection and pixel
    // caches still identify each expanded draw by its original part index.
    commands: Vec<PreparedCommand>,
    sources: CameraSourceRuns,
}

#[derive(Debug)]
struct CameraWorldResource {
    geometry: CameraWorldGeometry,
    uniforms: Uniforms,
}

#[derive(Debug)]
enum CameraWorldGeometry {
    Mesh(SurfaceMesh),
    // Center, radius and color vary per point. The frozen owner above
    // stores clipping, lighting and other material state once per cloud.
    Dots(Vec<CloudDot>),
}

impl CameraPreparationStats {
    fn observe(&mut self, resource: &CameraWorldResource, reused: bool) {
        match &resource.geometry {
            CameraWorldGeometry::Mesh(_) => {
                if reused {
                    self.meshes_reused += 1;
                } else {
                    self.meshes_built += 1;
                }
            }
            CameraWorldGeometry::Dots(rows) => {
                if reused {
                    self.dot_clouds_reused += 1;
                    self.dot_rows_reused += rows.len();
                } else {
                    self.dot_clouds_built += 1;
                    self.dot_rows_built += rows.len();
                }
            }
        }
    }
}

impl PreparedCameraScene {
    fn world_resource(
        &self,
        source: usize,
    ) -> Result<&CameraWorldResource, RetainedFrameRendererError> {
        self.world
            .get(source)
            .and_then(Option::as_deref)
            .ok_or(RetainedFrameRendererError::VectorPlanMismatch)
    }

    fn mesh(&self, source: usize) -> Result<(&SurfaceMesh, &Uniforms), RetainedFrameRendererError> {
        let resource = self.world_resource(source)?;
        let CameraWorldGeometry::Mesh(mesh) = &resource.geometry else {
            return Err(RetainedFrameRendererError::VectorPlanMismatch);
        };
        Ok((mesh, &resource.uniforms))
    }

    fn texture_material(
        &self,
        command: &PreparedCommand,
    ) -> Result<Option<crate::TextureMaterial<'_>>, RetainedFrameRendererError> {
        let (image, dark_image, surface) = match command {
            PreparedCommand::Surface {
                image: Some(image),
                dark_image,
                ..
            } => (*image, *dark_image, true),
            PreparedCommand::Image { image, .. } => (*image, None, false),
            _ => return Ok(None),
        };
        let image = self
            .images
            .get(image)
            .ok_or(RetainedFrameRendererError::VectorPlanMismatch)?;
        let dark = dark_image
            .map(|index| {
                self.images
                    .get(index)
                    .ok_or(RetainedFrameRendererError::VectorPlanMismatch)
            })
            .transpose()?;
        let mut material = if surface {
            crate::TextureMaterial::surface(image.texture(), dark.map(|image| image.texture()))
        } else {
            crate::TextureMaterial::image(image.texture())
        };
        material.sampler = image.sampler();
        Ok(Some(material))
    }
}

// The camera rasterizer reads geometry, styles and instance metadata, but not
// the tile-cache revision fold. Each packet owns its complete camera state.
// Ignore only that fold so camera motion can share immutable vector resources
// without copying the retained map and instance array for every in-flight frame.
fn same_camera_plan(previous: &RenderPlan, current: &RenderPlan) -> bool {
    previous.identity() == current.identity()
        && previous.epoch() == current.epoch()
        && previous.shapes().instances().len() == current.shapes().instances().len()
        && previous
            .shapes()
            .instances()
            .iter()
            .zip(current.shapes().instances())
            .all(|(before, after)| {
                let mut before = *before;
                before.revisions = after.revisions;
                before == *after
            })
        && previous.images().len() == current.images().len()
        && previous
            .images()
            .rows()
            .iter()
            .zip(current.images().rows())
            .all(|(before, after)| before.descriptor() == after.descriptor())
}

#[derive(Debug)]
struct CachedCameraScene {
    entries: Vec<CameraSceneEntry>,
    scene: Arc<PreparedCameraScene>,
}

impl CachedCameraScene {
    fn matches(&self, stage: &Stage, draw_plan: &DrawPlan) -> bool {
        self.entries.len() == draw_plan.items().len()
            && self
                .entries
                .iter()
                .zip(draw_plan.items())
                .all(|(cached, item)| {
                    cached.item == *item
                        && stage
                            .get(item.mob)
                            .is_some_and(|entry| cached.matches(entry))
                })
    }
}

#[derive(Debug)]
struct CameraSceneEntry {
    item: DrawItem,
    generation: Arc<()>,
    world: Option<Arc<CameraWorldResource>>,
    volatile: bool,
    storage: StorageIdentity,
    record_revision: u64,
    face_order: Option<Arc<[u32]>>,
    records: usize,
    primitive: RenderPrimitive,
    placement_revision: u64,
    placement: Placement,
    uniforms: Uniforms,
    image: Option<ImageResource>,
}

impl CameraSceneEntry {
    fn matches(&self, entry: &Entry) -> bool {
        !self.volatile
            && self.storage.matches(&entry.buffer)
            && self.record_revision == entry.buffer.revision()
            && match (
                self.face_order.as_deref(),
                entry.buffer.surface_face_order_for(entry.render_primitive()),
            ) {
                (Some(cached), Some(current)) => std::ptr::eq(cached, current),
                (None, None) => true,
                _ => false,
            }
            && self.records == entry.buffer.len()
            && self.primitive == entry.render_primitive()
            && self.placement_revision == entry.placement_revision()
            && self.placement.coefficients().map(f64::to_bits)
                == entry.placement().coefficients().map(f64::to_bits)
            && same_camera_uniforms(&self.uniforms, entry.uniforms())
            && self.image.as_ref() == entry.image_resource()
            // Foreign writes can bypass revision increments. Snapshot buffers
            // preserve these flags too; all camera record fields participate.
            && !entry
                .buffer
                .schema()
                .fields()
                .iter()
                .any(|field| entry.buffer.writable_view_affects(&field.name))
    }
}

fn same_camera_uniforms(before: &Uniforms, after: &Uniforms) -> bool {
    before == after
        && before.is_fixed_in_frame.to_bits() == after.is_fixed_in_frame.to_bits()
        && before.shading.map(f64::to_bits) == after.shading.map(f64::to_bits)
        && before.clip_planes.map(|plane| plane.map(f64::to_bits))
            == after.clip_planes.map(|plane| plane.map(f64::to_bits))
        && before.anti_alias_width.to_bits() == after.anti_alias_width.to_bits()
        && before.glow_factor.to_bits() == after.glow_factor.to_bits()
}

fn camera_scene_entries(
    stage: &Stage,
    draw_plan: &DrawPlan,
    previous: Option<&CachedCameraScene>,
) -> Result<Vec<CameraSceneEntry>, RetainedFrameRendererError> {
    let mut entries = Vec::new();
    entries
        .try_reserve_exact(draw_plan.items().len())
        .map_err(|_| RetainedFrameRendererError::AllocationFailed {
            resource: "camera-scene-entry",
            requested: draw_plan.items().len(),
        })?;
    for (index, item) in draw_plan.items().iter().enumerate() {
        let entry = stage
            .get(item.mob)
            .ok_or(RetainedFrameRendererError::InvalidPrimitive {
                mob: item.mob,
                reason: "draw-plan handle is stale",
            })?;
        // Keep a source identity only after every immutable dependency matches.
        // The same slot is a linear-time conservative lookup: reordered sources
        // receive new identities, never an accidental match through an index.
        let cached = previous
            .and_then(|previous| previous.entries.get(index))
            .filter(|cached| cached.item == *item && cached.matches(entry));
        let generation =
            cached.map_or_else(|| Arc::new(()), |cached| Arc::clone(&cached.generation));
        let world = cached.and_then(|cached| cached.world.as_ref().map(Arc::clone));
        let volatile = entry
            .buffer
            .schema()
            .fields()
            .iter()
            .any(|field| entry.buffer.writable_view_affects(&field.name));
        entries.push(CameraSceneEntry {
            item: *item,
            generation,
            world,
            volatile,
            storage: entry.buffer.storage_identity(),
            record_revision: entry.buffer.revision(),
            face_order: entry.buffer.shared_surface_face_order(entry.render_primitive()),
            records: entry.buffer.len(),
            primitive: entry.render_primitive(),
            placement_revision: entry.placement_revision(),
            placement: entry.placement(),
            uniforms: *entry.uniforms(),
            image: entry.image_resource().cloned(),
        });
    }
    Ok(entries)
}

fn prepare_camera_scene(
    plan: &mut RenderPlan,
    stage: &Stage,
    draw_plan: &DrawPlan,
    entries: &mut [CameraSceneEntry],
) -> Result<(PreparedCameraScene, CameraPreparationStats), RetainedFrameRendererError> {
    let mut image_frame = plan.prepare_image_frame()?;
    let mut world = Vec::new();
    let mut commands = Vec::new();
    let mut sources = CameraSourceRuns::default();
    let mut stats = CameraPreparationStats::default();
    world.try_reserve_exact(entries.len()).map_err(|_| {
        RetainedFrameRendererError::AllocationFailed {
            resource: "camera-world-resource",
            requested: entries.len(),
        }
    })?;
    commands.try_reserve_exact(entries.len()).map_err(|_| {
        RetainedFrameRendererError::AllocationFailed {
            resource: "prepared-command",
            requested: entries.len(),
        }
    })?;
    sources.reserve(entries.len()).map_err(|_| {
        RetainedFrameRendererError::AllocationFailed {
            resource: "camera-source-identity",
            requested: entries.len(),
        }
    })?;
    let mut vector_instance = 0u32;
    for (source_index, item) in draw_plan.items().iter().enumerate() {
        let source = &mut entries[source_index];
        let entry = stage
            .get(item.mob)
            .ok_or(RetainedFrameRendererError::InvalidPrimitive {
                mob: item.mob,
                reason: "draw-plan handle is stale",
            })?;
        let reused = source.world.is_some();
        if !reused {
            source.world = camera_world_resource(stage, item.mob, entry)?;
        }
        if let Some(resource) = &source.world {
            stats.observe(resource, reused);
        }
        world.push(source.world.as_ref().map(Arc::clone));
        let mut parts = 1;
        match entry.render_primitive() {
            RenderPrimitive::Vector => {
                commands.push(PreparedCommand::Vector(vector_instance));
                vector_instance = vector_instance.checked_add(1).ok_or(
                    RetainedFrameRendererError::InvalidPrimitive {
                        mob: item.mob,
                        reason: "vector instance index exceeds u32",
                    },
                )?;
            }
            RenderPrimitive::SurfaceGrid { .. }
            | RenderPrimitive::CameraSortedSurfaceGrid { .. }
            | RenderPrimitive::TriangleMesh
            | RenderPrimitive::CameraSortedTriangleMesh => {
                // Raster resources do not change a surface's topology.
                let image = entry
                    .image_resource()
                    .map(|resource| image_frame.intern(resource).map_err(SyncError::from))
                    .transpose()?;
                let dark_image = entry
                    .image_resource()
                    .and_then(fmn_mobject::ImageResource::dark_image)
                    .map(|resource| image_frame.intern(resource).map_err(SyncError::from))
                    .transpose()?;
                commands.push(PreparedCommand::Surface {
                    source: source_index,
                    image,
                    dark_image,
                });
            }
            RenderPrimitive::DotCloud => {
                parts = entry.buffer.len();
                if parts == 0 {
                    continue;
                }
                commands.push(PreparedCommand::DotCloud {
                    source: source_index,
                });
            }
            RenderPrimitive::ImageQuad => {
                let resource =
                    entry
                        .image_resource()
                        .ok_or(RetainedFrameRendererError::InvalidPrimitive {
                            mob: item.mob,
                            reason: "image primitive has no image resource",
                        })?;
                if resource.dark_image().is_some() {
                    return Err(RetainedFrameRendererError::InvalidPrimitive {
                        mob: item.mob,
                        reason: "light/dark textures require a surface or triangle mesh",
                    });
                }
                let image = image_frame.intern(resource).map_err(SyncError::from)?;
                commands.push(PreparedCommand::Image {
                    source: source_index,
                    image,
                });
            }
        }
        let end = sources.len().checked_add(parts).ok_or(
            RetainedFrameRendererError::InvalidPrimitive {
                mob: item.mob,
                reason: "camera draw count overflows usize",
            },
        )?;
        sources.push(end, &source.generation, source.volatile);
    }
    if usize::try_from(vector_instance).ok() != Some(plan.shapes().instances().len()) {
        return Err(RetainedFrameRendererError::VectorPlanMismatch);
    }
    Ok((
        PreparedCameraScene {
            images: image_frame,
            world,
            commands,
            sources,
        },
        stats,
    ))
}

fn camera_world_resource(
    stage: &Stage,
    mob: Mob,
    entry: &Entry,
) -> Result<Option<Arc<CameraWorldResource>>, RetainedFrameRendererError> {
    let geometry = match entry.render_primitive() {
        RenderPrimitive::Vector => return Ok(None),
        RenderPrimitive::SurfaceGrid { .. }
        | RenderPrimitive::CameraSortedSurfaceGrid { .. }
        | RenderPrimitive::CameraSortedTriangleMesh
        | RenderPrimitive::TriangleMesh => CameraWorldGeometry::Mesh(surface_mesh(stage, mob)?),
        RenderPrimitive::DotCloud => CameraWorldGeometry::Dots(cloud_points(stage, mob)?),
        RenderPrimitive::ImageQuad => {
            let image =
                entry
                    .image_resource()
                    .ok_or(RetainedFrameRendererError::InvalidPrimitive {
                        mob,
                        reason: "image primitive has no image resource",
                    })?;
            if image.dark_image().is_some() {
                return Err(RetainedFrameRendererError::InvalidPrimitive {
                    mob,
                    reason: "light/dark textures require a surface or triangle mesh",
                });
            }
            CameraWorldGeometry::Mesh(image_mesh(stage, mob)?)
        }
    };
    Ok(Some(Arc::new(CameraWorldResource {
        geometry,
        uniforms: *entry.uniforms(),
    })))
}

fn dot_draw(point: &CloudDot, uniforms: &Uniforms) -> TrueDotDraw {
    TrueDotDraw {
        center: point.center,
        radius: point.radius,
        color: point.color,
        glow_factor: uniforms.glow_factor,
        anti_alias_width: uniforms.anti_alias_width,
        shading: uniforms.shading,
        is_fixed_in_frame: uniforms.is_fixed_in_frame,
        clip_planes: uniforms.clip_planes,
        depth_test: uniforms.depth_test,
    }
}

fn camera_draws<'a>(
    plan: &'a RenderPlan,
    scene: &'a PreparedCameraScene,
) -> Result<Vec<ThreeDDraw<'a>>, RetainedFrameRendererError> {
    let commands = &scene.commands;
    let mut draws = Vec::new();
    draws.try_reserve_exact(scene.sources.len()).map_err(|_| {
        RetainedFrameRendererError::AllocationFailed {
            resource: "draw-reference",
            requested: scene.sources.len(),
        }
    })?;
    for command in commands {
        let draw = match *command {
            PreparedCommand::Vector(instance) => {
                ThreeDDraw::Vector(VectorDraw::new(plan, instance))
            }
            PreparedCommand::Surface { source, .. } => {
                let (mesh, uniforms) = scene.mesh(source)?;
                let mut draw = SurfaceDraw::new(mesh);
                if let Some(material) = scene.texture_material(command)? {
                    draw.material = SurfaceMaterial::Texture(material);
                }
                draw.shading = uniforms.shading;
                draw.is_fixed_in_frame = uniforms.is_fixed_in_frame;
                draw.clip_planes = uniforms.clip_planes;
                draw.depth_test = uniforms.depth_test;
                ThreeDDraw::Surface(draw)
            }
            PreparedCommand::DotCloud { source } => {
                let resource = scene.world_resource(source)?;
                let CameraWorldGeometry::Dots(rows) = &resource.geometry else {
                    return Err(RetainedFrameRendererError::VectorPlanMismatch);
                };
                draws.extend(
                    rows.iter().map(|point| ThreeDDraw::TrueDot(dot_draw(point, &resource.uniforms))),
                );
                continue;
            }
            PreparedCommand::Image { source, .. } => {
                let (mesh, uniforms) = scene.mesh(source)?;
                let material = scene
                    .texture_material(command)?
                    .ok_or(RetainedFrameRendererError::VectorPlanMismatch)?;
                let mut draw = SurfaceDraw::image(mesh, material.light);
                draw.material = SurfaceMaterial::Texture(material);
                draw.is_fixed_in_frame = uniforms.is_fixed_in_frame;
                draw.clip_planes = uniforms.clip_planes;
                draw.depth_test = uniforms.depth_test;
                ThreeDDraw::Surface(draw)
            }
        };
        draws.push(draw);
    }
    Ok(draws)
}

#[derive(Debug, Clone, Copy)]
enum PreparedCommand {    Vector(u32),
    Surface {
        source: usize,
        image: Option<u32>,
        dark_image: Option<u32>,
    },
    DotCloud {
        source: usize,
    },
    Image {
        source: usize,
        image: u32,
    },
}

fn record_vec3(
    stage: &Stage,
    mob: Mob,
    record: usize,
    field: &'static str,
) -> Result<Vec3, RetainedFrameRendererError> {
    let value = stage
        .get(mob)
        .and_then(|entry| entry.buffer.read(record, field))
        .and_then(|value| <[f32; 3]>::try_from(value.as_slice()).ok())
        .ok_or(RetainedFrameRendererError::InvalidPrimitive {
            mob,
            reason: "required vec3 record field is absent",
        })?;
    Ok(value.map(f64::from))
}

fn record_rgba(
    stage: &Stage,
    mob: Mob,
    record: usize,
) -> Result<LinearRgba, RetainedFrameRendererError> {
    let value = stage
        .get(mob)
        .and_then(|entry| entry.buffer.read(record, "rgba"))
        .and_then(|value| <[f32; 4]>::try_from(value.as_slice()).ok())
        .ok_or(RetainedFrameRendererError::InvalidPrimitive {
            mob,
            reason: "required rgba record field is absent",
        })?;
    let linearize_srgb = fmn_frame::transfer::srgb_decode;
    Ok(LinearRgba {
        r: linearize_srgb(f64::from(value[0])),
        g: linearize_srgb(f64::from(value[1])),
        b: linearize_srgb(f64::from(value[2])),
        a: f64::from(value[3]),
    })
}

fn normalized_or_zero(value: Vec3) -> Vec3 {
    let length = (value[0] * value[0] + value[1] * value[1] + value[2] * value[2]).sqrt();
    if length > 0.0 && length.is_finite() {
        [value[0] / length, value[1] / length, value[2] / length]
    } else {
        crate::three_d::normalize(value).unwrap_or([0.0; 3])
    }
}

pub(crate) fn surface_mesh(stage: &Stage, mob: Mob) -> Result<SurfaceMesh, RetainedFrameRendererError> {
    let entry = stage
        .get(mob)
        .ok_or(RetainedFrameRendererError::InvalidPrimitive {
            mob,
            reason: "surface handle is stale",
        })?;
    let records = entry.buffer.len();
    let placement = entry.placement();
    let normals = placement.normal_transform();
    let camera_sorted = matches!(
        entry.render_primitive(),
        RenderPrimitive::CameraSortedSurfaceGrid { .. } | RenderPrimitive::CameraSortedTriangleMesh
    );
    let mut sorting_bounds: Option<(Vec3, Vec3)> = None;
    let validity = fmn_mobject::stage::surface_validity(&entry.buffer).map_err(|_| {
        RetainedFrameRendererError::InvalidPrimitive {
            mob,
            reason: "surface validity records must be finite scalars in [0, 1]",
        }
    })?;
    let mut vertices = Vec::new();
    vertices.try_reserve_exact(records).map_err(|_| {
        RetainedFrameRendererError::InvalidPrimitive {
            mob,
            reason: "surface vertex allocation failed",
        }
    })?;
    for record in 0..records {
        let point = record_vec3(stage, mob, record, "point")?;
        let d_normal = record_vec3(stage, mob, record, "d_normal_point")?;
        if !fmn_mobject::stage::surface_sample_is_present(validity.as_deref(), record) {
            // Missing rows are not geometry: never transform their inert
            // storage or derive normals from it, even after a foreign edit.
            vertices.push(SurfaceVertex::colored(
                [0.0; 3],
                [0.0; 3],
                LinearRgba {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.0,
                },
            ));
            continue;
        }
        let normal = normalized_or_zero(normals.apply([
            d_normal[0] - point[0],
            d_normal[1] - point[1],
            d_normal[2] - point[2],
        ]));
        let position = placement.apply_point(point);
        if camera_sorted {
            let (low, high) = sorting_bounds.get_or_insert((position, position));
            for axis in 0..3 {
                low[axis] = low[axis].min(position[axis]);
                high[axis] = high[axis].max(position[axis]);
            }
        }
        let vertex = if entry.image_resource().is_some() {
            let uv = entry
                .buffer
                .read(record, "im_coords")
                .and_then(|value| <[f32; 2]>::try_from(value.as_slice()).ok())
                .ok_or(RetainedFrameRendererError::InvalidPrimitive {
                    mob,
                    reason: "textured surface im_coords field is absent",
                })?;
            let opacity = entry
                .buffer
                .read(record, "opacity")
                .and_then(|value| value.first().copied())
                .ok_or(RetainedFrameRendererError::InvalidPrimitive {
                    mob,
                    reason: "textured surface opacity field is absent",
                })?;
            if !uv.iter().all(|value| value.is_finite()) || !opacity.is_finite() {
                return Err(RetainedFrameRendererError::InvalidPrimitive {
                    mob,
                    reason: "textured surface UV and opacity must be finite",
                });
            }
            SurfaceVertex::textured(position, normal, uv.map(f64::from), f64::from(opacity))
        } else {
            SurfaceVertex::colored(position, normal, record_rgba(stage, mob, record)?)
        };
        vertices.push(vertex);
    }
    let mut mesh = match entry.render_primitive().surface_resolution() {
        Some((nu, nv)) => {
            if nu.checked_mul(nv) != Some(records) {
                return Err(RetainedFrameRendererError::InvalidPrimitive {
                    mob,
                    reason: "surface resolution does not match record count",
                });
            }
            let nu =
                u32::try_from(nu).map_err(|_| RetainedFrameRendererError::InvalidPrimitive {
                    mob,
                    reason: "surface u resolution exceeds u32",
                })?;
            let nv =
                u32::try_from(nv).map_err(|_| RetainedFrameRendererError::InvalidPrimitive {
                    mob,
                    reason: "surface v resolution exceeds u32",
                })?;
            SurfaceMesh::from_uv_grid(vertices, (nu, nv))
                .map_err(RetainedFrameRendererError::ThreeD)?
        }
        None => {
            if !records.is_multiple_of(3) {
                return Err(RetainedFrameRendererError::InvalidPrimitive {
                    mob,
                    reason: "triangle mesh record count is not divisible by three",
                });
            }
            let count = u32::try_from(records).map_err(|_| {
                RetainedFrameRendererError::InvalidPrimitive {
                    mob,
                    reason: "triangle mesh vertex count exceeds u32",
                }
            })?;
            SurfaceMesh::new(vertices, (0..count).collect())
                .map_err(RetainedFrameRendererError::ThreeD)?
        }
    };
    if let Some(order) = entry.buffer.surface_face_order_for(entry.render_primitive()) {
        mesh.apply_face_order(order)
            .map_err(RetainedFrameRendererError::ThreeD)?;
    }
    if let Some(validity) = validity {
        mesh.retain_triangles(|triangle| {
            triangle
                .iter()
                .all(|&index| validity[index as usize] == 1.0)
        });
    }
    if let Some((low, high)) = sorting_bounds {
        mesh.set_camera_sort_center(std::array::from_fn(|axis| {
            low[axis] * 0.5 + high[axis] * 0.5
        }));
    }
    Ok(if camera_sorted {
        mesh.always_sort_to_camera()
    } else {
        mesh
    })
}

fn image_mesh(stage: &Stage, mob: Mob) -> Result<SurfaceMesh, RetainedFrameRendererError> {
    let entry = stage
        .get(mob)
        .ok_or(RetainedFrameRendererError::InvalidPrimitive {
            mob,
            reason: "image handle is stale",
        })?;
    if entry.buffer.len() != 6 {
        return Err(RetainedFrameRendererError::InvalidPrimitive {
            mob,
            reason: "image quad must contain exactly six records",
        });
    }
    let placement = entry.placement();
    let mut vertices = Vec::new();
    vertices
        .try_reserve_exact(6)
        .map_err(|_| RetainedFrameRendererError::AllocationFailed {
            resource: "image-mesh vertex",
            requested: 6,
        })?;
    for record in 0..6 {
        let point = placement.apply_point(record_vec3(stage, mob, record, "point")?);
        let uv = entry
            .buffer
            .read(record, "im_coords")
            .and_then(|value| <[f32; 2]>::try_from(value.as_slice()).ok())
            .ok_or(RetainedFrameRendererError::InvalidPrimitive {
                mob,
                reason: "image im_coords field is absent",
            })?;
        let opacity = entry
            .buffer
            .read(record, "opacity")
            .and_then(|value| value.first().copied())
            .map(f64::from)
            .ok_or(RetainedFrameRendererError::InvalidPrimitive {
                mob,
                reason: "image opacity field is absent",
            })?;
        vertices.push(SurfaceVertex::textured(
            point,
            [0.0, 0.0, 1.0],
            uv.map(f64::from),
            opacity,
        ));
    }
    SurfaceMesh::new(vertices, (0..6).collect()).map_err(RetainedFrameRendererError::ThreeD)
}

/// Point transforms move the centers of camera-facing discs. Radius is an
/// authoritative world-space record, not an axis of the retained placement:
/// the Reference's DotCloud.scale explicitly updates it, whereas stretch,
/// apply_matrix and a parent Group's point transforms leave it unchanged.
/// Applying placement to the radius here would also make baking a point/data
/// view change the rendered size, since only pointlike fields are baked.
fn cloud_points(stage: &Stage, mob: Mob) -> Result<Vec<CloudDot>, RetainedFrameRendererError> {
    let entry = stage
        .get(mob)
        .ok_or(RetainedFrameRendererError::InvalidPrimitive {
            mob,
            reason: "dot-cloud handle is stale",
        })?;
    let placement = entry.placement();
    let mut points = Vec::new();
    points.try_reserve_exact(entry.buffer.len()).map_err(|_| {
        RetainedFrameRendererError::InvalidPrimitive {
            mob,
            reason: "dot-cloud draw allocation failed",
        }
    })?;
    for record in 0..entry.buffer.len() {
        let radius = entry
            .buffer
            .read(record, "radius")
            .and_then(|value| value.first().copied())
            .map(f64::from)
            .ok_or(RetainedFrameRendererError::InvalidPrimitive {
                mob,
                reason: "dot-cloud radius field is absent",
            })?;
        points.push(CloudDot {
            center: placement.apply_point(record_vec3(stage, mob, record, "point")?),
            radius,
            color: record_rgba(stage, mob, record)?,
        });
    }
    Ok(points)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CameraConfig, ScreenMap, Viewport};
    use fmn_core::color::LinearRgba;
    use fmn_mobject::{
        ImageColorSpace, ImageResource, ImageSampler, Mobject, RecordBuffer, RecordSchema,
        RenderPrimitive,
    };

    fn config(threads: usize) -> RetainedFrameRendererConfig {
        RetainedFrameRendererConfig {
            frame: FrameConfig::new(
                Viewport {
                    width: 32,
                    height: 18,
                },
                ScreenMap {
                    scale: 2.25,
                    origin: [16.0, 9.0],
                    y_up: false,
                },
                LinearRgba {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 1.0,
                },
            ),
            tiling: Tiling {
                macro_tile: 16,
                fine_tile: 8,
            },
            engine: EngineIdentity::certified(),
            threads,
        }
    }
    fn camera() -> Camera {
        Camera::new(CameraConfig {
            resolution: (32, 18),
            background: config(1).frame.background,
            ..CameraConfig::default()
        })
        .expect("valid test camera")
    }
    fn vector() -> Mobject {
        let mut buffer = RecordBuffer::new(RecordSchema::vmobject(), 3).expect("small vector");
        buffer.write_range(
            "point",
            0,
            &[-1.5, -1.0, 0.0, 0.0, 1.25, 0.0, 1.5, -1.0, 0.0],
        );
        buffer.write_range("fill_rgba", 0, &[0.1, 0.3, 1.0, 0.8].repeat(3));
        Mobject::from_buffer(buffer)
    }
    fn surface(resolution: (usize, usize)) -> Mobject {
        let schema = RecordSchema::new(
            &[("point", 3), ("d_normal_point", 3), ("rgba", 4)],
            &["point"],
            &["point", "d_normal_point"],
        )
        .expect("surface schema");
        let mut buffer = RecordBuffer::new(schema, 4).expect("small surface");
        buffer.write_range(
            "point",
            0,
            &[
                -2.5, -1.5, 0.2, -2.5, 0.5, 0.2, -0.5, -1.5, 0.2, -0.5, 0.5, 0.2,
            ],
        );
        buffer.write_range(
            "d_normal_point",
            0,
            &[
                -2.5, -1.5, 1.2, -2.5, 0.5, 1.2, -0.5, -1.5, 1.2, -0.5, 0.5, 1.2,
            ],
        );
        buffer.write_range("rgba", 0, &[1.0, 0.2, 0.1, 0.9].repeat(4));
        Mobject::from_buffer(buffer)
            .with_render_primitive(RenderPrimitive::SurfaceGrid { resolution })
    }
    fn dot_cloud() -> Mobject {
        let schema = RecordSchema::new(
            &[("point", 3), ("radius", 1), ("rgba", 4)],
            &["point"],
            &["point"],
        )
        .expect("dot schema");
        let mut buffer = RecordBuffer::new(schema, 1).expect("one dot");
        buffer.write(0, "point", &[2.0, 0.5, 0.5]);
        buffer.write(0, "radius", &[0.45]);
        buffer.write(0, "rgba", &[0.2, 1.0, 0.2, 1.0]);
        Mobject::from_buffer(buffer).with_render_primitive(RenderPrimitive::DotCloud)
    }
    fn triangle_mesh() -> Mobject {
        let schema = RecordSchema::new(
            &[("point", 3), ("d_normal_point", 3), ("rgba", 4)],
            &["point"],
            &["point", "d_normal_point"],
        )
        .expect("triangle schema");
        let mut buffer = RecordBuffer::new(schema, 3).expect("one triangle");
        buffer.write_range(
            "point",
            0,
            &[0.5, -1.5, 0.4, 1.5, 0.25, 0.4, 2.5, -1.5, 0.4],
        );
        buffer.write_range(
            "d_normal_point",
            0,
            &[0.5, -1.5, 1.4, 1.5, 0.25, 1.4, 2.5, -1.5, 1.4],
        );
        buffer.write_range("rgba", 0, &[0.9, 0.8, 0.1, 0.9].repeat(3));
        Mobject::from_buffer(buffer).with_render_primitive(RenderPrimitive::TriangleMesh)
    }
    fn image_quad(camera: &Camera, pixels: Vec<u8>) -> Mobject {
        let schema = RecordSchema::new(
            &[("point", 3), ("im_coords", 2), ("opacity", 1)],
            &["point"],
            &["point"],
        )
        .expect("image schema");
        let mut buffer = RecordBuffer::new(schema, 6).expect("image records");
        let scale = camera.frame().scale();
        let half_width = fmn_core::constants::FRAME_WIDTH * scale / 2.0;
        let half_height = fmn_core::constants::FRAME_HEIGHT * scale / 2.0;
        #[allow(clippy::cast_possible_truncation)]
        buffer.write_range(
            "point",
            0,
            &[
                -half_width as f32,
                half_height as f32,
                0.0,
                -half_width as f32,
                -half_height as f32,
                0.0,
                half_width as f32,
                half_height as f32,
                0.0,
                half_width as f32,
                -half_height as f32,
                0.0,
                half_width as f32,
                half_height as f32,
                0.0,
                -half_width as f32,
                -half_height as f32,
                0.0,
            ],
        );
        buffer.write_range(
            "im_coords",
            0,
            &[0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 0.0, 0.0, 1.0],
        );
        buffer.write_range("opacity", 0, &[1.0; 6]);
        let resource = ImageResource::rgba8(
            2,
            2,
            pixels,
            ImageColorSpace::Linear,
            ImageSampler::default(),
        )
        .expect("valid test image");
        Mobject::from_buffer(buffer).with_image_resource(resource)
    }
    fn pixel(frame: &FrameBuffer, x: usize, y: usize) -> [f64; 4] {
        let stride = frame.layout().stride(0);
        let offset = y * stride + x * 8;
        let bytes = &frame.plane(0)[offset..offset + 8];
        std::array::from_fn(|component| {
            let at = component * 2;
            fmn_frame::half::f16_to_f64(u16::from_le_bytes([bytes[at], bytes[at + 1]]))
        })
    }

    fn fresh_camera_bits(stage: &Stage, camera: &Camera) -> Vec<u8> {
        fresh_camera_bits_with_identity(stage, camera, EngineIdentity::certified())
    }

    fn fresh_camera_bits_with_identity(
        stage: &Stage,
        camera: &Camera,
        identity: EngineIdentity,
    ) -> Vec<u8> {
        // Independent serial oracle: compile directly without retaining or
        // rebinding the owned projection under test.
        let mut plan = RenderPlan::new();
        plan.sync(stage, camera.revision()).unwrap();
        let draw_plan = stage.draw_plan();
        let mut entries = camera_scene_entries(stage, &draw_plan, None).unwrap();
        let (scene, _) = prepare_camera_scene(&mut plan, stage, &draw_plan, &mut entries).unwrap();
        plan.commit_image_frame(scene.images.clone());
        let draws = camera_draws(&plan, &scene).unwrap();
        crate::ThreeDJob::new(camera, &draws, config(1).tiling)
            .unwrap()
            .with_identity(identity)
            .unwrap()
            .render(1)
            .unwrap()
            .as_bytes()
            .to_vec()
    }

    #[test]
    fn surface_holes_render_exactly_the_surviving_triangles() {
        let mut masked = surface((2, 2));
        masked.buffer =
            fmn_mobject::stage::with_surface_validity(&masked.buffer, &[0.0, 1.0, 1.0, 1.0])
                .unwrap();
        // Deliberately move the inert row far away: neither topology nor ink
        // may be influenced by its finite storage placeholder.
        masked.buffer.write(0, "point", &[1000.0, -1000.0, 1000.0]);
        let mut expected_buffer = RecordBuffer::new(masked.buffer.schema().clone(), 3).unwrap();
        for field in masked.buffer.schema().fields() {
            for (row, source) in [1, 2, 3].into_iter().enumerate() {
                expected_buffer.write(
                    row,
                    &field.name,
                    &masked.buffer.read(source, &field.name).unwrap(),
                );
            }
        }
        let expected = Mobject::from_buffer(expected_buffer)
            .with_render_primitive(RenderPrimitive::TriangleMesh);
        let mut stage = Stage::new();
        let mob = stage.add(masked);
        stage.add_to_scene(mob).unwrap();
        let mesh = surface_mesh(&stage, mob).unwrap();
        assert_eq!(mesh.indices(), &[1, 2, 3]);
        let mut reference = Stage::new();
        let expected = reference.add(expected);
        reference.add_to_scene(expected).unwrap();
        let camera = camera();
        for threads in [1, 3] {
            let mut renderer = RetainedFrameRenderer::new(config(threads)).unwrap();
            renderer.render_with_camera(&stage, &camera).unwrap();
            let actual = renderer.frame().as_bytes().to_vec();
            assert_eq!(actual, fresh_camera_bits(&reference, &camera));
            assert_ne!(actual, fresh_camera_bits(&Stage::new(), &camera));
            stage.get_mut(mob).unwrap().buffer.write_range(
                fmn_mobject::stage::SURFACE_VALIDITY_FIELD,
                0,
                &[0.0; 4],
            );
            renderer.render_with_camera(&stage, &camera).unwrap();
            let absent = renderer.frame().as_bytes().to_vec();
            assert_eq!(absent, fresh_camera_bits(&Stage::new(), &camera));
            stage.get_mut(mob).unwrap().buffer.write_range(
                fmn_mobject::stage::SURFACE_VALIDITY_FIELD,
                0,
                &[0.0, 1.0, 1.0, 1.0],
            );
        }
    }

    #[test]
    fn explicit_complete_surface_mask_preserves_finite_frame_bits() {
        let mut stage = Stage::new();
        let mob = stage.add(surface((2, 2)));
        stage.add_to_scene(mob).unwrap();
        let camera = camera();
        let expected = fresh_camera_bits(&stage, &camera);
        let entry = stage.get_mut(mob).unwrap();
        entry.buffer = fmn_mobject::stage::with_surface_validity(&entry.buffer, &[1.0; 4]).unwrap();
        assert_eq!(fresh_camera_bits(&stage, &camera), expected);
    }

    #[test]
    fn extreme_finite_similarities_preserve_surface_lighting() {
        let mut object = surface((2, 2));
        object.uniforms.shading = [0.5, 0.2, 0.3];
        let shading = object.uniforms.shading;
        let mut stage = Stage::new();
        let mob = stage.add(object);
        stage.add_to_scene(mob).unwrap();
        let base_camera = camera();

        // The authored plane faces +z. Supply that direction explicitly to
        // the oracle, independently of retained d_normal_point conversion.
        let oracle = SurfaceMesh::from_uv_grid(
            (0..4)
                .map(|record| {
                    SurfaceVertex::colored(
                        record_vec3(&stage, mob, record, "point").unwrap(),
                        [0.0, 0.0, 1.0],
                        record_rgba(&stage, mob, record).unwrap(),
                    )
                })
                .collect(),
            (2, 2),
        )
        .unwrap();
        let mut oracle_draw = crate::SurfaceDraw::new(&oracle);
        oracle_draw.shading = shading;
        let draws = [ThreeDDraw::Surface(oracle_draw)];
        let expected = crate::ThreeDJob::new(&base_camera, &draws, config(1).tiling)
            .unwrap()
            .render(1)
            .unwrap();
        assert_ne!(
            expected.as_bytes(),
            fresh_camera_bits(&Stage::new(), &base_camera)
        );

        // Power-of-two similarities preserve all projected point bits. Both
        // placements and camera states remain finite and publicly admissible,
        // but squaring their normal and lighting vectors over/underflows.
        for threads in [1, 4, 16] {
            let mut renderer = RetainedFrameRenderer::new(config(threads)).unwrap();
            for scale in [
                1.0,
                f64::from_bits(423_u64 << 52),
                f64::from_bits(1623_u64 << 52),
            ] {
                stage
                    .set_placement(
                        mob,
                        Placement::new(
                            [[scale, 0.0, 0.0], [0.0, scale, 0.0], [0.0, 0.0, scale]],
                            [0.0; 3],
                        ),
                    )
                    .unwrap();
                let mut camera = base_camera.clone();
                camera
                    .frame_mut()
                    .set_shape(base_camera.frame().shape().map(|value| value * scale))
                    .unwrap();
                camera
                    .set_light_source_position(
                        base_camera
                            .light_source_position()
                            .map(|value| value * scale),
                    )
                    .unwrap();
                renderer.render_with_camera(&stage, &camera).unwrap();
                assert_eq!(
                    renderer.frame().as_bytes(),
                    expected.as_bytes(),
                    "scale {scale:e}, threads {threads}"
                );
                renderer.render_with_camera(&stage, &camera).unwrap();
                assert!(renderer.last_camera_frame_reused());
                assert_eq!(renderer.frame().as_bytes(), expected.as_bytes());
            }
        }
    }

    #[test]
    fn camera_tile_override_retires_only_camera_pixels_and_keeps_frozen_captures() {
        let camera = camera();
        let mut stage = Stage::new();
        for object in [vector(), surface((2, 2)), dot_cloud()] {
            let mob = stage.add(object);
            stage.add_to_scene(mob).unwrap();
        }
        let baseline = config(1).tiling;
        let mut configured = config(1);
        configured.engine = EngineIdentity::fast();
        configured.tiling = Tiling {
            macro_tile: 256,
            fine_tile: 32,
        };
        let mut renderer = RetainedFrameRenderer::new(configured).unwrap();
        let allocation = renderer.frame().as_bytes().as_ptr();
        assert_eq!(renderer.camera_tiling(), configured.tiling);
        let original = renderer.prepare_with_camera(&stage, &camera).unwrap();
        renderer.render_with_camera(&stage, &camera).unwrap();
        let original_pixels = renderer.frame().as_bytes().to_vec();
        renderer.render_with_camera(&stage, &camera).unwrap();
        assert!(renderer.last_camera_frame_reused());
        assert!(renderer.last_frame_reused());

        renderer.set_camera_tiling(baseline);
        assert_eq!(renderer.camera_tiling(), baseline);
        assert_eq!(renderer.config.tiling, configured.tiling);
        assert!(renderer.camera_projection.is_none());
        assert!(renderer.camera_pixels.upgrade().is_none());
        assert!(!renderer.last_camera_frame_reused());
        assert!(!renderer.last_frame_reused());
        let changed = renderer.prepare_with_camera(&stage, &camera).unwrap();
        assert_eq!(changed.projection.tiling, baseline);
        assert_eq!(original.projection.tiling, configured.tiling);
        assert!(!Arc::ptr_eq(&original.projection, &changed.projection));
        assert!(Arc::ptr_eq(&original.scene, &changed.scene));
        assert!(Arc::ptr_eq(&original.plan, &changed.plan));
        renderer.render_with_camera(&stage, &camera).unwrap();
        assert!(!renderer.last_camera_frame_reused());
        assert_eq!(
            renderer.frame().as_bytes(),
            fresh_camera_bits_with_identity(&stage, &camera, configured.engine)
        );
        assert_eq!(renderer.frame().as_bytes().as_ptr(), allocation);
        assert_eq!(original.render(1).unwrap().as_bytes(), original_pixels);

        renderer.render_with_camera(&stage, &camera).unwrap();
        assert!(renderer.last_camera_frame_reused());
        let completed = renderer.raster_team_stats().frames_completed;
        renderer.set_camera_tiling(baseline);
        let repeated = renderer.prepare_with_camera(&stage, &camera).unwrap();
        assert!(Arc::ptr_eq(&changed.projection, &repeated.projection));
        renderer.render_with_camera(&stage, &camera).unwrap();
        assert!(renderer.last_camera_frame_reused());
        assert_eq!(renderer.raster_team_stats().frames_completed, completed);
    }

    #[test]
    fn camera_tile_override_preserves_planar_tiles_and_static_frame_reuse() {
        let mut stage = Stage::new();
        let mob = stage.add(vector());
        stage.add_to_scene(mob).unwrap();
        let mut configured = config(1);
        configured.engine = EngineIdentity::fast();
        configured.tiling = Tiling {
            macro_tile: 256,
            fine_tile: 32,
        };
        let mut renderer = RetainedFrameRenderer::new(configured).unwrap();
        renderer.render(&stage, 0).unwrap();
        let pixels = renderer.frame().as_bytes().to_vec();
        let completed = renderer.raster_team_stats().frames_completed;
        let allocation = renderer.frame().as_bytes().as_ptr();
        renderer.set_camera_tiling(config(1).tiling);
        renderer.render(&stage, 0).unwrap();
        assert!(renderer.last_frame_reused());
        assert_eq!(renderer.binning.tiling(), configured.tiling);
        assert_eq!(renderer.raster_team_stats().frames_completed, completed);
        assert_eq!(renderer.frame().as_bytes(), pixels);
        assert_eq!(renderer.frame().as_bytes().as_ptr(), allocation);
    }

    #[test]
    fn camera_captures_and_pixel_tiles_keep_cpu_engine_identities_separate() {
        let mut camera = camera();
        let mut stage = Stage::new();
        let mut roots = Vec::new();
        for object in [
            vector(),
            surface((2, 2)),
            dot_cloud(),
            triangle_mesh(),
            image_quad(&camera, [213, 71, 119, 131].repeat(4)),
        ] {
            let mob = stage.add(object);
            stage.add_to_scene(mob).unwrap();
            roots.push(mob);
        }
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        let identities = [
            EngineIdentity::certified(),
            EngineIdentity {
                tier: crate::Tier::Scalar,
                ..EngineIdentity::fast()
            },
            EngineIdentity::fast(),
            EngineIdentity {
                tier: crate::Tier::COMPILED,
                ..EngineIdentity::certified()
            },
        ];
        let mut captures: Vec<PreparedCameraFrame> = Vec::new();
        let mut expected = Vec::new();
        for identity in identities {
            renderer.config.engine = identity;
            let capture = renderer.prepare_with_camera(&stage, &camera).unwrap();
            assert_eq!(capture.engine_identity(), identity);
            if let Some(previous) = captures.last() {
                assert!(!previous.same_capture(&capture));
                assert!(Arc::ptr_eq(&previous.scene, &capture.scene));
                assert!(Arc::ptr_eq(&previous.plan, &capture.plan));
            }
            expected.push(fresh_camera_bits_with_identity(&stage, &camera, identity));
            captures.push(capture);
        }
        // Replay must carry the selected engine after all mutable inputs and
        // the renderer which prepared them have changed or disappeared.
        for root in roots {
            stage.shift(root, [4.0, -2.0, 1.0]);
        }
        camera.frame_mut().set_center([2.0, 0.0, 0.0]).unwrap();
        drop(renderer);
        drop(stage);
        drop(camera);

        for threads in [1, 4] {
            let mut team = RasterTeam::new(threads).unwrap();
            let mut cache =
                PixelTileCache::with_budgets(PixelTileCache::DEFAULT_KEY_BUDGET_BYTES, 0);
            let mut pixels = FrameBuffer::new(captures[0].layout().unwrap());
            for (position, index) in [0, 0, 1, 1, 2, 2, 3, 3, 0, 0].into_iter().enumerate() {
                pixels.plane_mut(0).fill(0xA5);
                let stats = captures[index]
                    .render_cached_into_with_team(&mut team, &mut cache, &mut pixels)
                    .unwrap();
                assert_eq!(pixels.as_bytes(), expected[index]);
                assert_eq!(stats.cache, cache.stats());
                if position % 2 == 0 {
                    assert_eq!(stats.cache.hits, 0, "another engine cannot supply pixels");
                    assert!(stats.cache.misses > 0);
                } else {
                    assert!(
                        stats.cache.hits > 0,
                        "the same engine must reuse exact tiles"
                    );
                    assert_eq!(stats.cache.misses, 0);
                }
                assert_eq!(captures[index].engine_identity(), identities[index]);
            }
        }
    }

    #[test]
    fn camera_refuses_invalid_cpu_identity_before_retaining_inputs() {
        let camera = camera();
        let mut stage = Stage::new();
        let mob = stage.add(vector());
        stage.add_to_scene(mob).unwrap();
        for identity in [
            EngineIdentity::metal(),
            EngineIdentity {
                engine: crate::EngineKind::Cuda,
                ..EngineIdentity::fast()
            },
            EngineIdentity {
                renderer_version: crate::RENDERER_VERSION + 1,
                ..EngineIdentity::fast()
            },
        ] {
            let mut configuration = config(1);
            configuration.engine = identity;
            let mut renderer = RetainedFrameRenderer::new(configuration).unwrap();
            let pixels = renderer.frame().as_bytes().to_vec();
            assert!(matches!(
                renderer.prepare_with_camera(&stage, &camera),
                Err(RetainedFrameRendererError::ThreeD(ThreeDError::Engine(_)))
            ));
            assert!(renderer.camera_scene.is_none());
            assert!(renderer.camera_plan.is_none());
            assert!(renderer.camera_projection.is_none());
            assert_eq!(renderer.frame().as_bytes(), pixels);
        }
    }

    #[test]
    fn unchanged_camera_projection_is_shared_and_replayed_concurrently() {
        let camera = camera();
        let mut stage = Stage::new();
        for object in [
            image_quad(&camera, [40, 70, 100, 255].repeat(4)),
            vector(),
            surface((2, 2)),
            dot_cloud(),
            triangle_mesh(),
        ] {
            let mob = stage.add(object);
            stage.add_to_scene(mob).unwrap();
        }
        let expected = fresh_camera_bits(&stage, &camera);
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        let first = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let repeated = renderer.prepare_with_camera(&stage, &camera).unwrap();
        assert!(Arc::ptr_eq(&first.projection, &repeated.projection));
        assert!(first.projection.prepared.lock().unwrap().is_none());
        drop(renderer);
        drop(stage);
        drop(camera);
        // All workers race a cold projection after the capture owner and
        // live image resources are gone. They share its successful result.
        std::thread::scope(|scope| {
            let replays: Vec<_> = [1, 4, 16]
                .into_iter()
                .map(|threads| {
                    let frozen = &repeated;
                    scope.spawn(move || {
                        let mut team = RasterTeam::new(threads).unwrap();
                        let mut pixels = FrameBuffer::new(frozen.layout().unwrap());
                        frozen
                            .render_into_with_team(&mut team, &mut pixels)
                            .unwrap();
                        pixels
                    })
                })
                .collect();
            for replay in replays {
                assert_eq!(replay.join().unwrap().as_bytes(), expected);
            }
        });
        let projection = Arc::clone(first.projection.prepared.lock().unwrap().as_ref().unwrap());
        for threads in [4, 1] {
            assert_eq!(first.render(threads).unwrap().as_bytes(), expected);
            assert!(Arc::ptr_eq(
                &projection,
                repeated
                    .projection
                    .prepared
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap(),
            ));
        }
        let mut destination = FrameBuffer::new(first.layout().unwrap());
        destination.plane_mut(0).fill(0xA5);
        let untouched = destination.as_bytes().to_vec();
        assert!(matches!(
            first.render_into(0, &mut destination),
            Err(RetainedFrameRendererError::InvalidThreads)
        ));
        assert_eq!(destination.as_bytes(), untouched);
    }

    #[test]
    fn projection_cache_keys_complete_camera_values_even_when_revisions_match() {
        let base = CameraConfig {
            resolution: (32, 18),
            ..CameraConfig::default()
        };
        let original_camera = Camera::new(base.clone()).unwrap();
        let mut stage = Stage::new();
        for object in [vector(), surface((2, 2)), dot_cloud()] {
            let mob = stage.add(object);
            stage.add_to_scene(mob).unwrap();
        }
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        let original = renderer
            .prepare_with_camera(&stage, &original_camera)
            .unwrap();
        for change in 0..11 {
            let mut changed = base.clone();
            match change {
                0 => changed.background.r = 0.25,
                1 => changed.light_source_position = [3.0, -2.0, 4.0],
                2 => changed.samples = 4,
                3 => changed.resolution = (24, 24),
                4 => changed.fps += 1,
                5 => changed.max_allowable_norm *= 0.75,
                6 => {
                    changed.frame.set_center([0.7, -0.2, 0.3]).unwrap();
                }
                7 => {
                    changed.frame.set_width(12.0).unwrap();
                }
                8 => {
                    changed
                        .frame
                        .set_field_of_view(base.frame.field_of_view() * 0.8)
                        .unwrap();
                }
                9 => {
                    changed
                        .frame
                        .set_orientation([0.0, 0.0, 0.2, 0.98])
                        .unwrap();
                }
                _ => changed.background.r = -0.0,
            }
            let changed = Camera::new(changed).unwrap();
            assert_eq!(original_camera.revision(), changed.revision());
            if change == 10 {
                assert_eq!(
                    original_camera, changed,
                    "float equality ignores signed zero"
                );
            }
            // Return to the original capture so every case independently
            // exercises its key rather than inheriting the previous change.
            let before = renderer
                .prepare_with_camera(&stage, &original_camera)
                .unwrap();
            let after = renderer.prepare_with_camera(&stage, &changed).unwrap();
            assert!(Arc::ptr_eq(&original.scene, &after.scene));
            assert!(Arc::ptr_eq(&original.plan, &after.plan));
            assert!(!Arc::ptr_eq(&before.projection, &after.projection));
            let expected = fresh_camera_bits(&stage, &changed);
            for threads in [1, 4, 16] {
                assert_eq!(after.render(threads).unwrap().as_bytes(), expected);
            }
        }
    }

    #[test]
    fn renderer_retains_only_the_most_recent_camera_projection() {
        let camera = camera();
        let mut stage = Stage::new();
        let mob = stage.add(vector());
        stage.add_to_scene(mob).unwrap();
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        let first = renderer.prepare_with_camera(&stage, &camera).unwrap();
        first.render(1).unwrap();
        let first_projection = Arc::downgrade(&first.projection);
        drop(first);
        assert!(first_projection.upgrade().is_some());
        stage.shift(mob, [0.5, 0.0, 0.0]);
        let next = renderer.prepare_with_camera(&stage, &camera).unwrap();
        next.render(1).unwrap();
        assert!(first_projection.upgrade().is_none());
        let next_projection = Arc::downgrade(&next.projection);
        drop(next);
        assert!(next_projection.upgrade().is_some());
        renderer.render(&stage, camera.revision()).unwrap();
        assert!(next_projection.upgrade().is_none());
    }

    #[test]
    fn projection_cache_observes_uniform_float_bits_without_a_revision_change() {
        let camera = camera();
        let mut stage = Stage::new();
        let mob = stage.add(surface((2, 2)));
        stage.add_to_scene(mob).unwrap();
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        let first = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let before = *stage.uniforms(mob).unwrap();
        let revision = stage.get(mob).unwrap().buffer.revision();
        stage.uniforms_mut(mob).unwrap().shading[0] = -0.0;
        assert_eq!(before, *stage.uniforms(mob).unwrap());
        assert_eq!(revision, stage.get(mob).unwrap().buffer.revision());
        let changed = renderer.prepare_with_camera(&stage, &camera).unwrap();
        assert!(!Arc::ptr_eq(&first.scene, &changed.scene));
        assert!(!Arc::ptr_eq(&first.projection, &changed.projection));
        let expected = fresh_camera_bits(&stage, &camera);
        for threads in [1, 4, 16] {
            assert_eq!(changed.render(threads).unwrap().as_bytes(), expected);
        }
    }

    #[test]
    fn camera_motion_reuses_world_resources_and_frozen_vector_plan() {
        let mut camera = camera();
        let mut stage = Stage::new();
        for object in [vector(), surface((2, 2)), dot_cloud(), triangle_mesh()] {
            let mob = stage.add(object);
            stage.add_to_scene(mob).unwrap();
        }
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        let first = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let mut frames = vec![(first, fresh_camera_bits(&stage, &camera))];
        for step in 1..=3 {
            camera
                .frame_mut()
                .set_center([f64::from(step) * 0.4, 0.0, 0.0])
                .unwrap();
            camera
                .set_light_source_position([f64::from(step), -3.0, 5.0])
                .unwrap();
            let frame = renderer.prepare_with_camera(&stage, &camera).unwrap();
            assert!(Arc::ptr_eq(&frames[0].0.scene, &frame.scene));
            assert!(Arc::ptr_eq(&frames[0].0.plan, &frame.plan));
            assert!(!Arc::ptr_eq(
                &frames.last().unwrap().0.projection,
                &frame.projection
            ));
            frames.push((frame, fresh_camera_bits(&stage, &camera)));
        }
        assert_ne!(frames[0].1, frames[3].1);
        drop(renderer);
        drop(stage);
        for (frame, expected) in frames.into_iter().rev() {
            for threads in [1, 4, 16] {
                assert_eq!(frame.render(threads).unwrap().as_bytes(), expected);
            }
        }
    }

    #[test]
    fn camera_local_edits_share_world_resources_without_retaining_old_scenes() {
        let camera = camera();
        let mut stage = Stage::new();
        let vector = stage.add(vector());
        let mesh = stage.add(surface((2, 2)));
        let dots = stage.add(dot_cloud());
        stage.add_many_to_scene(&[vector, mesh, dots]).unwrap();
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        let first = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let first_bits = fresh_camera_bits(&stage, &camera);
        let entries = &renderer.camera_scene.as_ref().unwrap().entries;
        let mesh_index = entries
            .iter()
            .position(|entry| entry.item.mob == mesh)
            .unwrap();
        let dot_index = entries
            .iter()
            .position(|entry| entry.item.mob == dots)
            .unwrap();
        let first_scene = Arc::downgrade(&first.scene);
        let first_mesh = Arc::downgrade(first.scene.world[mesh_index].as_ref().unwrap());
        let shared_dots = Arc::downgrade(first.scene.world[dot_index].as_ref().unwrap());
        assert_eq!(renderer.camera_preparation_stats().meshes_built, 1);
        assert_eq!(renderer.camera_preparation_stats().dot_rows_built, 1);

        stage.shift(vector, [0.5, 0.0, 0.0]);
        let second = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let second_bits = fresh_camera_bits(&stage, &camera);
        assert!(!Arc::ptr_eq(&first.scene, &second.scene));
        for index in [mesh_index, dot_index] {
            assert!(Arc::ptr_eq(
                first.scene.world[index].as_ref().unwrap(),
                second.scene.world[index].as_ref().unwrap(),
            ));
        }
        assert_eq!(renderer.camera_preparation_stats().meshes_built, 0);
        assert_eq!(renderer.camera_preparation_stats().meshes_reused, 1);
        assert_eq!(renderer.camera_preparation_stats().dot_rows_reused, 1);

        stage.shift(mesh, [-0.5, 0.0, 0.0]);
        let third = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let third_bits = fresh_camera_bits(&stage, &camera);
        assert!(!Arc::ptr_eq(
            second.scene.world[mesh_index].as_ref().unwrap(),
            third.scene.world[mesh_index].as_ref().unwrap(),
        ));
        assert!(Arc::ptr_eq(
            second.scene.world[dot_index].as_ref().unwrap(),
            third.scene.world[dot_index].as_ref().unwrap(),
        ));
        assert_eq!(renderer.camera_preparation_stats().meshes_built, 1);
        assert_eq!(renderer.camera_preparation_stats().dot_rows_reused, 1);
        for threads in [1, 4, 16] {
            assert_eq!(first.render(threads).unwrap().as_bytes(), first_bits);
            assert_eq!(second.render(threads).unwrap().as_bytes(), second_bits);
            assert_eq!(third.render(threads).unwrap().as_bytes(), third_bits);
        }
        drop(first);
        drop(second);
        assert!(first_scene.upgrade().is_none());
        assert!(first_mesh.upgrade().is_none());
        assert!(shared_dots.upgrade().is_some());
        drop(renderer);
        drop(stage);
        assert!(
            shared_dots.upgrade().is_some(),
            "the last capture owns its dot rows"
        );
        drop(third);
        assert!(shared_dots.upgrade().is_none());
    }

    #[test]
    fn camera_resource_cache_observes_records_uniforms_placement_and_order() {
        let camera = camera();
        let mut stage = Stage::new();
        let vector = stage.add(vector());
        let surface = stage.add(surface((2, 2)));
        stage.add_to_scene(vector).unwrap();
        stage.add_to_scene(surface).unwrap();
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        let first = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let mut frames = vec![(first, fresh_camera_bits(&stage, &camera))];
        for step in 0..6 {
            match step {
                0 => {
                    stage
                        .set_placement(surface, Placement::from_translation([1.0, 0.0, 0.0]))
                        .unwrap();
                }
                1 => {
                    stage.get_mut(surface).unwrap().buffer.write_range(
                        "rgba",
                        0,
                        &[0.1, 0.8, 0.3, 0.8].repeat(4),
                    );
                }
                2 => {
                    stage.set_shading(surface, [0.2, 0.4, 0.1], false);
                }
                3 => {
                    stage.get_mut(vector).unwrap().buffer.write_range(
                        "fill_rgba",
                        0,
                        &[0.9, 0.1, 0.4, 0.8].repeat(3),
                    );
                }
                4 => {
                    stage
                        .get_mut(vector)
                        .unwrap()
                        .buffer
                        .write(1, "point", &[0.5, 1.75, 0.0]);
                }
                _ => stage.bring_to_front(vector).unwrap(),
            }
            let frame = renderer.prepare_with_camera(&stage, &camera).unwrap();
            let previous = &frames.last().unwrap().0;
            assert!(!Arc::ptr_eq(&previous.scene, &frame.scene));
            assert!(!Arc::ptr_eq(&previous.projection, &frame.projection));
            if matches!(step, 3 | 4) {
                assert!(!Arc::ptr_eq(&previous.plan, &frame.plan));
            }
            frames.push((frame, fresh_camera_bits(&stage, &camera)));
        }
        for (frame, expected) in frames.into_iter().rev() {
            for threads in [1, 4] {
                assert_eq!(frame.render(threads).unwrap().as_bytes(), expected);
            }
        }
    }

    #[test]
    fn camera_resources_never_reuse_writable_view_observations() {
        let camera = camera();
        let mut stage = Stage::new();
        let mob = stage.add(surface((2, 2)));
        stage.add_to_scene(mob).unwrap();
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        let first = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let first_bits = first.render(1).unwrap().as_bytes().to_vec();
        let view = stage
            .get_mut(mob)
            .unwrap()
            .buffer
            .export_field_view("rgba", true)
            .unwrap();
        let viewed = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let repeated = renderer.prepare_with_camera(&stage, &camera).unwrap();
        assert!(!Arc::ptr_eq(&viewed.scene, &repeated.scene));
        assert!(!Arc::ptr_eq(&viewed.projection, &repeated.projection));
        let revision = stage.get(mob).unwrap().buffer.revision();
        for record in 0..4 {
            assert!(view.write_foreign(record, "rgba", &[0.0, 1.0, 0.0, 1.0]));
        }
        assert_eq!(revision, stage.get(mob).unwrap().buffer.revision());
        let changed = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let expected = fresh_camera_bits(&stage, &camera);
        assert_ne!(expected, first_bits);
        assert!(!Arc::ptr_eq(&repeated.scene, &changed.scene));
        assert!(!Arc::ptr_eq(&repeated.projection, &changed.projection));
        let frozen_stage = stage.freeze_render_state().materialize();
        let snapshot = renderer
            .prepare_with_camera(&frozen_stage, &camera)
            .unwrap();
        let snapshot_repeat = renderer
            .prepare_with_camera(&frozen_stage, &camera)
            .unwrap();
        assert!(!Arc::ptr_eq(&snapshot.scene, &snapshot_repeat.scene));
        assert!(!Arc::ptr_eq(
            &snapshot.projection,
            &snapshot_repeat.projection
        ));
        drop(view);
        let clean = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let clean_repeat = renderer.prepare_with_camera(&stage, &camera).unwrap();
        assert!(Arc::ptr_eq(&clean.scene, &clean_repeat.scene));
        assert!(Arc::ptr_eq(&clean.projection, &clean_repeat.projection));
        for threads in [1, 4] {
            assert_eq!(first.render(threads).unwrap().as_bytes(), first_bits);
            assert_eq!(changed.render(threads).unwrap().as_bytes(), expected);
            assert_eq!(snapshot.render(threads).unwrap().as_bytes(), expected);
            assert_eq!(clean_repeat.render(threads).unwrap().as_bytes(), expected);
        }
    }

    #[test]
    fn camera_resource_cache_distinguishes_replacement_storage_with_equal_revisions() {
        let camera = camera();
        let mut stage = Stage::new();
        let mob = stage.add(surface((2, 2)));
        stage.add_to_scene(mob).unwrap();
        let mut replacement = stage.get(mob).unwrap().buffer.deep_clone();
        let view = replacement.export_field_view("rgba", true).unwrap();
        for record in 0..4 {
            assert!(view.write_foreign(record, "rgba", &[0.0, 0.1, 1.0, 1.0]));
        }
        drop(view);
        // Match the view-detach bump without changing the original pixels.
        stage
            .get_mut(mob)
            .unwrap()
            .buffer
            .write(0, "rgba", &[1.0, 0.2, 0.1, 0.9]);
        assert_eq!(
            replacement.revision(),
            stage.get(mob).unwrap().buffer.revision()
        );
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        let first = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let first_bits = first.render(1).unwrap().as_bytes().to_vec();
        stage.get_mut(mob).unwrap().buffer = replacement;
        let second = renderer.prepare_with_camera(&stage, &camera).unwrap();
        assert!(!Arc::ptr_eq(&first.scene, &second.scene));
        assert!(!Arc::ptr_eq(&first.projection, &second.projection));
        let second_bits = fresh_camera_bits(&stage, &camera);
        assert_ne!(first_bits, second_bits);
        for threads in [1, 4] {
            assert_eq!(first.render(threads).unwrap().as_bytes(), first_bits);
            assert_eq!(second.render(threads).unwrap().as_bytes(), second_bits);
        }
    }

    #[test]
    fn frozen_camera_frames_are_send_and_retain_mixed_scene_bits_after_edits() {
        fn send_sync<T: Send + Sync + 'static>() {}
        send_sync::<PreparedCameraFrame>();
        let mut camera = camera();
        let mut stage = Stage::new();
        let mut roots = Vec::new();
        for mobject in [
            vector(),
            surface((2, 2)),
            dot_cloud(),
            triangle_mesh(),
            image_quad(&camera, [230, 40, 90, 255].repeat(4)),
        ] {
            let mob = stage.add(mobject);
            stage.add_to_scene(mob).unwrap();
            roots.push(mob);
        }
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        renderer.render_with_camera(&stage, &camera).unwrap();
        let expected = renderer.frame().as_bytes().to_vec();
        let frozen = renderer.prepare_with_camera(&stage, &camera).unwrap();
        for root in roots {
            stage.shift(root, [3.0, 1.0, 0.0]);
        }
        camera.frame_mut().set_center([1.0, -2.0, 0.0]).unwrap();
        camera
            .set_background(LinearRgba {
                r: 0.4,
                g: 0.1,
                b: 0.2,
                a: 1.0,
            })
            .unwrap();
        renderer.render_with_camera(&stage, &camera).unwrap();
        assert_ne!(expected, renderer.frame().as_bytes());
        drop(renderer);
        drop(stage);
        drop(camera);
        std::thread::spawn(move || {
            for threads in [1, 2, 4] {
                assert_eq!(frozen.render(threads).unwrap().as_bytes(), expected);
            }
            assert!(frozen.render(0).is_err());
        })
        .join()
        .unwrap();
    }

    #[test]
    fn frozen_camera_frames_keep_successive_camera_and_texture_revisions_separate() {
        let mut camera = camera();
        let mut stage = Stage::new();
        let mob = stage.add(image_quad(&camera, [250, 0, 0, 255].repeat(4)));
        stage.add_to_scene(mob).unwrap();
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        let first = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let first_bits = first.render(1).unwrap().as_bytes().to_vec();
        let resource = ImageResource::rgba8(
            2,
            2,
            [0, 250, 0, 255].repeat(4),
            ImageColorSpace::Linear,
            ImageSampler::default(),
        )
        .unwrap();
        stage.set_image_resource(mob, Some(resource)).unwrap();
        let second = renderer.prepare_with_camera(&stage, &camera).unwrap();
        assert!(!Arc::ptr_eq(&first.projection, &second.projection));
        let second_bits = fresh_camera_bits(&stage, &camera);
        camera.frame_mut().set_center([1.0, 0.0, 0.0]).unwrap();
        let third = renderer.prepare_with_camera(&stage, &camera).unwrap();
        assert!(!Arc::ptr_eq(&second.projection, &third.projection));
        renderer.render_with_camera(&stage, &camera).unwrap();
        let third_bits = renderer.frame().as_bytes().to_vec();
        assert_ne!(first_bits, second_bits);
        assert_ne!(second_bits, third_bits);
        drop(renderer);
        drop(stage);
        for threads in [1, 4, 16] {
            let mut team = RasterTeam::new(threads).unwrap();
            let workers = team.worker_ids();
            for (frame, expected) in [
                (&third, &third_bits),
                (&second, &second_bits),
                (&first, &first_bits),
            ] {
                let mut pixels = FrameBuffer::new(frame.layout().unwrap());
                frame.render_into_with_team(&mut team, &mut pixels).unwrap();
                assert_eq!(pixels.as_bytes(), expected);
                assert_eq!(team.worker_ids(), workers);
                assert_eq!(
                    team.stats().band_buffer_bytes,
                    if threads == 1 { 0 } else { 32 * 18 * 8 },
                );
            }
            assert_eq!(team.stats().frames_completed, 3);
        }
    }

    #[test]
    fn camera_team_preserves_padding_and_bounds_storage_across_resize() {
        let mut team = RasterTeam::new(4).unwrap();
        let workers = team.worker_ids();
        for (width, height) in [(63, 17), (7, 41), (31, 23), (8, 8)] {
            let camera = Camera::new(CameraConfig {
                resolution: (width, height),
                background: config(1).frame.background,
                ..CameraConfig::default()
            })
            .unwrap();
            let mut stage = Stage::new();
            for object in [
                vector(),
                image_quad(&camera, [40, 70, 100, 255].repeat(4)),
                surface((2, 2)),
                dot_cloud(),
            ] {
                let mob = stage.add(object);
                stage.add_to_scene(mob).unwrap();
            }
            let expected = fresh_camera_bits(&stage, &camera);
            let mut resized = config(4);
            resized.frame.viewport = Viewport { width, height };
            let mut renderer = RetainedFrameRenderer::new(resized).unwrap();
            let frozen = renderer.prepare_with_camera(&stage, &camera).unwrap();
            let row_bytes = width as usize * 8;
            let stride = row_bytes + 24;
            let mut pixels = FrameBuffer::new(
                fmn_frame::FrameLayout::with_strides(
                    fmn_frame::PixelFormat::Rgba16F,
                    width,
                    height,
                    &[stride],
                )
                .unwrap(),
            );
            pixels.plane_mut(0).fill(0x53);
            frozen
                .render_into_with_team(&mut team, &mut pixels)
                .unwrap();
            for (actual, expected) in pixels
                .plane(0)
                .chunks_exact(stride)
                .zip(expected.chunks_exact(row_bytes))
            {
                assert_eq!(&actual[..row_bytes], expected);
                assert!(actual[row_bytes..].iter().all(|byte| *byte == 0x53));
            }
            assert_eq!(team.worker_ids(), workers);
            assert_eq!(team.stats().band_buffer_bytes, row_bytes * height as usize);
            let completed = team.stats().frames_completed;
            for layout in [
                fmn_frame::FrameLayout::tight(fmn_frame::PixelFormat::Rgba8, width, height)
                    .unwrap(),
                fmn_frame::FrameLayout::tight(fmn_frame::PixelFormat::Rgba16F, width + 1, height)
                    .unwrap(),
            ] {
                let mut invalid = FrameBuffer::new(layout);
                invalid.plane_mut(0).fill(0x74);
                assert!(
                    frozen
                        .render_into_with_team(&mut team, &mut invalid)
                        .is_err()
                );
                assert!(invalid.as_bytes().iter().all(|byte| *byte == 0x74));
                assert_eq!(team.stats().frames_completed, completed);
                assert_eq!(team.worker_ids(), workers);
            }
        }
    }

    #[test]
    fn camera_worker_failure_preserves_pixels_and_recovers_on_the_same_team() {
        let camera = camera();
        let mut stage = Stage::new();
        let mob = stage.add(vector());
        stage.add_to_scene(mob).unwrap();
        let mut renderer = RetainedFrameRenderer::new(config(4)).unwrap();
        renderer.render_with_camera(&stage, &camera).unwrap();
        let previous = renderer.frame().as_bytes().to_vec();
        let workers = renderer.raster_team.as_ref().unwrap().worker_ids();
        assert!(renderer.cache().retained_camera_bytes() > 0);
        let previous_serial = renderer.cache().serial();
        stage.shift(mob, [0.5, 0.0, 0.0]);
        renderer.raster_team.as_ref().unwrap().panic_next_frame();
        assert!(matches!(
            renderer.render_with_camera(&stage, &camera),
            Err(RetainedFrameRendererError::RasterWorkerPanicked),
        ));
        assert_eq!(renderer.frame().as_bytes(), previous);
        assert!(!renderer.last_camera_frame_reused());
        assert!(!renderer.last_frame_reused());
        assert_ne!(renderer.cache().serial(), previous_serial);
        assert_eq!(renderer.cache().stats(), crate::CacheStats::default());
        assert_eq!(renderer.raster_team_stats().frames_completed, 1);
        let expected = fresh_camera_bits(&stage, &camera);
        assert_ne!(expected, previous);
        renderer.render_with_camera(&stage, &camera).unwrap();
        assert_eq!(renderer.frame().as_bytes(), expected);
        assert!(
            renderer.cache().stats().misses > 0,
            "failed tiles were not published"
        );
        assert_eq!(renderer.raster_team_stats().frames_completed, 2);
        renderer.render(&stage, camera.revision()).unwrap();
        renderer.render_with_camera(&stage, &camera).unwrap();
        assert_eq!(renderer.frame().as_bytes(), expected);
        assert_eq!(renderer.raster_team_stats().frames_completed, 4);
        assert_eq!(renderer.raster_team.as_ref().unwrap().worker_ids(), workers);
    }

    #[test]
    fn zero_threads_fail_before_frame_allocation() {
        assert!(matches!(
            RetainedFrameRenderer::new(config(0)),
            Err(RetainedFrameRendererError::InvalidThreads)
        ));
    }
    #[test]
    fn fixed_camera_reuses_the_same_retained_frame_owner() {
        let stage = Stage::new();
        let mut renderer = RetainedFrameRenderer::new(config(1)).expect("valid renderer");
        renderer.render(&stage, 0).expect("first frame");
        let first = renderer.frame().as_bytes().to_vec();
        let second = renderer.render(&stage, 0).expect("retained frame");
        assert_eq!(renderer.frame().as_bytes(), first);
        assert!(second.cache.hits > 0 || second.cache.misses == 0);
    }
    #[test]
    fn camera_bound_vector_projection_is_not_silently_substituted_for_affine_output() {
        let camera = camera();
        let mut stage = Stage::new();
        let mob = stage.add(vector());
        stage.add_to_scene(mob).expect("live root");
        let mut affine = RetainedFrameRenderer::new(config(1)).expect("valid renderer");
        affine
            .render(&stage, camera.revision())
            .expect("affine vector frame");
        let mut camera_bound = RetainedFrameRenderer::new(config(1)).expect("valid renderer");
        camera_bound
            .render_with_camera(&stage, &camera)
            .expect("camera-bound vector frame");
        assert_ne!(affine.frame().as_bytes(), camera_bound.frame().as_bytes());
    }
    /// Blue-channel coverage of each row (the vector fill is blue on black).
    fn row_blue(frame: &FrameBuffer) -> Vec<f64> {
        (0..18)
            .map(|y| (0..32).map(|x| pixel(frame, x, y)[2]).sum())
            .collect()
    }
    /// Topmost and bottommost rows the shape covers.
    fn covered_extent(rows: &[f64]) -> (usize, usize) {
        let covered: Vec<usize> = (0..rows.len()).filter(|&y| rows[y] > 0.05).collect();
        (covered[0], *covered.last().expect("the shape is visible"))
    }
    #[test]
    fn object_plus_y_is_the_top_of_a_scene_frame_on_both_routes() {
        // fm-sq8.9: the triangle points +Y, so its narrow apex belongs at the top.
        let mut stage = Stage::new();
        let mob = stage.add(vector());
        stage.add_to_scene(mob).expect("live root");
        let mut oriented = config(1);
        oriented.frame.map.y_up = true;
        let mut retained = RetainedFrameRenderer::new(oriented).expect("valid renderer");
        retained.render(&stage, 0).expect("oriented 2D frame");
        let up = row_blue(retained.frame());
        let (top, bottom) = covered_extent(&up);
        assert!(
            up[top] < up[bottom],
            "apex must be at the top of the frame: rows {up:?}"
        );
        let mut camera_route = RetainedFrameRenderer::new(oriented).expect("valid renderer");
        camera_route
            .render_with_camera(&stage, &camera())
            .expect("camera frame");
        let projected = row_blue(camera_route.frame());
        let (top, bottom) = covered_extent(&projected);
        assert!(
            projected[top] < projected[bottom],
            "the camera route agrees on orientation: rows {projected:?}"
        );
        let mut raw = RetainedFrameRenderer::new(config(1)).expect("valid renderer");
        raw.render(&stage, 0).expect("raw frame");
        let mirrored: Vec<f64> = row_blue(raw.frame()).into_iter().rev().collect();
        for (row, (a, b)) in up.iter().zip(&mirrored).enumerate() {
            assert!((a - b).abs() < 1e-2, "row {row}: {a} vs mirrored {b}");
        }
    }
    #[test]
    fn camera_route_renders_one_mixed_vector_surface_dot_painter_sequence() {
        let camera = camera();
        let mut empty_renderer = RetainedFrameRenderer::new(config(1)).expect("valid renderer");
        empty_renderer
            .render_with_camera(&Stage::new(), &camera)
            .expect("empty background");
        let background = empty_renderer.frame().as_bytes().to_vec();
        let mut stage = Stage::new();
        for mobject in [vector(), surface((2, 2)), dot_cloud(), triangle_mesh()] {
            let mob = stage.add(mobject);
            stage.add_to_scene(mob).expect("live root");
        }
        let mut one = RetainedFrameRenderer::new(config(1)).expect("valid renderer");
        assert!(matches!(
            one.render(&stage, camera.revision()),
            Err(RetainedFrameRendererError::CameraRequired { .. })
        ));
        one.render_with_camera(&stage, &camera)
            .expect("mixed camera-bound frame");
        assert_ne!(one.frame().as_bytes(), background);
        let mut four = RetainedFrameRenderer::new(config(4)).expect("valid renderer");
        four.render_with_camera(&stage, &camera)
            .expect("same mixed frame at four threads");
        assert_eq!(one.frame().as_bytes(), four.frame().as_bytes());
    }

    #[test]
    fn dot_glow_uniform_invalidates_cached_pixels_and_preserves_frozen_frames() {
        let camera = camera();
        let mut stage = Stage::new();
        let mob = stage.add(dot_cloud());
        stage.add_to_scene(mob).unwrap();
        let points = stage.get_points(mob).unwrap();
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        let hard = renderer.prepare_with_camera(&stage, &camera).unwrap();
        renderer.render_with_camera(&stage, &camera).unwrap();
        let hard_pixels = renderer.frame().as_bytes().to_vec();

        stage.get_mut(mob).unwrap().uniforms_mut().glow_factor = 2.0;
        renderer.render_with_camera(&stage, &camera).unwrap();
        let glow_pixels = renderer.frame().as_bytes().to_vec();
        let glow = renderer.prepare_with_camera(&stage, &camera).unwrap();
        assert_ne!(hard_pixels, glow_pixels);
        assert!(!Arc::ptr_eq(&hard.scene, &glow.scene));
        assert!(!Arc::ptr_eq(&hard.projection, &glow.projection));
        assert_eq!(stage.get_points(mob).unwrap(), points);

        stage.get_mut(mob).unwrap().uniforms_mut().glow_factor = 0.0;
        renderer.render_with_camera(&stage, &camera).unwrap();
        assert_eq!(renderer.frame().as_bytes(), hard_pixels);
        for threads in [1, 4, 16] {
            assert_eq!(hard.render(threads).unwrap().as_bytes(), hard_pixels);
            assert_eq!(glow.render(threads).unwrap().as_bytes(), glow_pixels);
        }
    }

    #[test]
    fn custom_glow_columns_never_control_dot_material() {
        let camera = camera();
        let mut stage = Stage::new();
        let mob = stage.add(dot_cloud());
        stage.add_to_scene(mob).unwrap();
        stage.get_mut(mob).unwrap().uniforms_mut().glow_factor = 2.0;
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        renderer.render_with_camera(&stage, &camera).unwrap();
        let original = renderer.frame().as_bytes().to_vec();

        // Even an authored non-scalar field with the same name is just data.
        let schema = RecordSchema::new(
            &[("point", 3), ("radius", 1), ("rgba", 4), ("glow_factor", 2)],
            &["point"],
            &["point"],
        )
        .unwrap();
        let mut buffer = RecordBuffer::new(schema, 1).unwrap();
        for field in ["point", "radius", "rgba"] {
            let values = stage.get(mob).unwrap().buffer.read_column(field).unwrap();
            buffer.write_range(field, 0, &values);
        }
        buffer.write(0, "glow_factor", &[-7.0, 31.0]);
        stage.get_mut(mob).unwrap().buffer = buffer;
        let frozen = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let draws = camera_draws(&frozen.plan, &frozen.scene).unwrap();
        let [ThreeDDraw::TrueDot(draw)] = draws.as_slice() else {
            panic!("expected one dot")
        };
        assert_eq!(draw.glow_factor, 2.0);
        renderer.render_with_camera(&stage, &camera).unwrap();
        assert_eq!(renderer.frame().as_bytes(), original);
        stage
            .get_mut(mob)
            .unwrap()
            .buffer
            .write(0, "glow_factor", &[99.0, -5.0]);
        renderer.render_with_camera(&stage, &camera).unwrap();
        assert_eq!(renderer.frame().as_bytes(), original);
    }

    #[test]
    fn zero_radius_live_edits_invalidate_projection_and_keep_frozen_frames() {
        let camera = camera();
        let mut empty = RetainedFrameRenderer::new(config(1)).unwrap();
        empty.render_with_camera(&Stage::new(), &camera).unwrap();
        for threads in [1, 4, 16] {
            let mut stage = Stage::new();
            let mob = stage.add(dot_cloud());
            stage.add_to_scene(mob).unwrap();
            let mut renderer = RetainedFrameRenderer::new(config(threads)).unwrap();
            renderer.render_with_camera(&stage, &camera).unwrap();
            let visible = renderer.frame().as_bytes().to_vec();
            assert_ne!(visible, empty.frame().as_bytes());

            stage
                .get_mut(mob)
                .unwrap()
                .buffer
                .write(0, "radius", &[0.0]);
            let invisible = renderer.prepare_with_camera(&stage, &camera).unwrap();
            assert_eq!(
                invisible.render(threads).unwrap().as_bytes(),
                empty.frame().as_bytes()
            );

            stage
                .get_mut(mob)
                .unwrap()
                .buffer
                .write(0, "radius", &[0.45]);
            renderer.render_with_camera(&stage, &camera).unwrap();
            assert_eq!(renderer.frame().as_bytes(), visible);
            assert_eq!(
                invisible.render(threads).unwrap().as_bytes(),
                empty.frame().as_bytes(),
                "later radius edits must not change the frozen invisible frame"
            );
        }
    }

    #[test]
    fn cloud_command_runs_preserve_texture_indices_and_cached_painter_order() {
        fn cloud(points: &[f32]) -> Mobject {
            let mut object = dot_cloud();
            object.buffer.resize(points.len()).unwrap();
            for (row, &x) in points.iter().enumerate() {
                object.buffer.write(row, "point", &[x, 0.0, 0.5]);
                object.buffer.write(row, "radius", &[0.9]);
                object.buffer.write(row, "rgba", &[0.8, 0.2, 0.1, 0.7]);
            }
            object
        }
        let camera = camera();
        let make_stage = |expanded| {
            let mut stage = Stage::new();
            for (positions, color) in [
                (&[-2., -1., 0.][..], [22, 170, 240, 90]),
                (&[][..], [210, 170, 30, 90]),
                (&[1., 2.][..], [20, 255, 70, 90]),
            ] {
                if expanded {
                    for x in positions {
                        let dot = stage.add(cloud(std::slice::from_ref(x)));
                        stage.add_to_scene(dot).unwrap();
                    }
                } else {
                    let mob = stage.add(cloud(positions));
                    stage.add_to_scene(mob).unwrap();
                }
                let image = stage.add(image_quad(&camera, color.repeat(4)));
                stage.add_to_scene(image).unwrap();
            }
            stage
        };
        // Each explicit singleton gets its own command, so the oracle needs
        // no expansion or index translation, even for the last texture.
        let expected = fresh_camera_bits(&make_stage(true), &camera);
        let grouped = make_stage(false);
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        let frozen = renderer.prepare_with_camera(&grouped, &camera).unwrap();
        assert_eq!(frozen.scene.commands.len(), 5);
        assert_eq!(frozen.scene.sources.len(), 8);
        for (draw, command) in [0, 0, 0, 1, 2, 3, 3, 4].into_iter().enumerate() {
            assert_eq!(frozen.scene.sources.command_index(draw), Some(command));
        }
        assert_eq!(frozen.scene.sources.command_index(8), None);
        assert_eq!(frozen.render(1).unwrap().as_bytes(), expected);
        let mut pixels = FrameBuffer::new(frozen.layout().unwrap());
        for threads in [1, 4] {
            let mut team = RasterTeam::new(threads).unwrap();
            let mut cache = PixelTileCache::new();
            for warm in [false, true] {
                pixels.plane_mut(0).fill(0xa5);
                let stats = frozen
                    .render_cached_into_with_team(&mut team, &mut cache, &mut pixels)
                    .unwrap();
                assert_eq!(pixels.as_bytes(), expected);
                if warm {
                    assert!(stats.cache.hits > 0);
                }
            }
        }
    }

    #[test]
    fn compact_cloud_rows_bind_all_frozen_uniforms_and_match_explicit_dots() {
        // One camera-world record per point, independent of the number of
        // clip planes. Exercise the actual stored type to catch a regression.
        let mut stage = Stage::new();
        let mut object = dot_cloud();
        object.buffer.resize(2).unwrap();
        object.buffer.write(1, "point", &[1.5, 0.0, -0.25]);
        object.buffer.write(1, "rgba", &[1.0, 0.0, 0.0, 0.6]);
        object.buffer.write(1, "radius", &[0.8]);
        let mob = stage.add(object);
        stage.add_to_scene(mob).unwrap();
        let shift = [0.5, -0.25, 0.0];
        stage
            .set_placement(
                mob,
                Placement::new([[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]], shift),
            )
            .unwrap();
        let u = stage.uniforms_mut(mob).unwrap();
        u.glow_factor = 1.5;
        u.anti_alias_width = 0.4;
        u.shading = [0.1, 0.3, 0.5];
        u.is_fixed_in_frame = 0.25;
        u.clip_planes[0] = [1., 0., 0., -1.95];
        u.depth_test = true;
        let u = *u;

        let camera = camera();
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        let frozen = renderer.prepare_with_camera(&stage, &camera).unwrap();
        let CameraWorldGeometry::Dots(rows) = &frozen.scene.world_resource(0).unwrap().geometry
        else {
            panic!("expected the frozen cloud table");
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(
            std::mem::size_of_val(&rows[0]),
            8 * std::mem::size_of::<f64>()
        );
        assert!(std::mem::size_of_val(&rows[0]) < std::mem::size_of::<TrueDotDraw>() / 2);

        // Independent oracle: explicit world centers, the original colors
        // and all six shared uniforms. Do not rebuild it from retained rows.
        let oracle = [
            ([2.5, 0.25, 0.5], 0.45f32, [0.2f32, 1., 0.2, 1.]),
            ([2.0, -0.25, -0.25], 0.8f32, [1.0f32, 0., 0., 0.6]),
        ]
        .map(|(center, radius, [r, g, b, a])| {
            let decode = |x| fmn_frame::transfer::srgb_decode(f64::from(x));
            ThreeDDraw::TrueDot(TrueDotDraw {
                center,
                radius: f64::from(radius),
                color: LinearRgba {
                    r: decode(r),
                    g: decode(g),
                    b: decode(b),
                    a: f64::from(a),
                },
                glow_factor: u.glow_factor,
                anti_alias_width: u.anti_alias_width,
                shading: u.shading,
                is_fixed_in_frame: u.is_fixed_in_frame,
                clip_planes: u.clip_planes,
                depth_test: u.depth_test,
            })
        });
        let expected = crate::ThreeDJob::new(&camera, &oracle, config(1).tiling)
            .unwrap()
            .render(1)
            .unwrap();
        assert_ne!(
            expected.as_bytes(),
            fresh_camera_bits(&Stage::new(), &camera)
        );
        stage.uniforms_mut(mob).unwrap().clip_planes[0][3] = -99.;
        let mut actual = FrameBuffer::new(frozen.layout().unwrap());
        for threads in [1, 4] {
            frozen.render_into(threads, &mut actual).unwrap();
            assert_eq!(actual.as_bytes(), expected.as_bytes());
        }
    }

    #[test]
    fn dot_cloud_affine_placement_preserves_round_world_space_radii() {
        let cases = [
            (
                "uniform point scale",
                [[2.0, 0.0, 0.0], [0.0, 2.0, 0.0], [0.0, 0.0, 2.0]],
                [4.0, 1.0, 1.0],
            ),
            (
                "nonuniform scale",
                [[2.0, 0.0, 0.0], [0.0, 0.5, 0.0], [0.0, 0.0, 1.0]],
                [4.0, 0.25, 0.5],
            ),
            (
                "shear",
                [[1.0, 0.5, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
                [2.25, 0.5, 0.5],
            ),
            (
                "reflection",
                [[-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
                [-2.0, 0.5, 0.5],
            ),
            (
                "collapsed axis",
                [[0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
                [0.0, 0.5, 0.5],
            ),
            ("collapsed centers", [[0.0; 3]; 3], [0.0; 3]),
        ];
        let camera = camera();
        let mut empty = RetainedFrameRenderer::new(config(1)).unwrap();
        empty.render_with_camera(&Stage::new(), &camera).unwrap();
        for (name, linear, center) in cases {
            let mut expected = Stage::new();
            let mut explicit = dot_cloud();
            explicit
                .buffer
                .write(0, "point", &center.map(|value| value as f32));
            let root = expected.add(explicit);
            expected.add_to_scene(root).unwrap();
            let mut reference = RetainedFrameRenderer::new(config(1)).unwrap();
            reference.render_with_camera(&expected, &camera).unwrap();
            assert_ne!(
                reference.frame().as_bytes(),
                empty.frame().as_bytes(),
                "{name}"
            );
            for threads in [1, 4, 16] {
                let mut stage = Stage::new();
                let mob = stage.add(dot_cloud());
                stage.add_to_scene(mob).unwrap();
                stage
                    .set_placement(mob, Placement::new(linear, [0.0; 3]))
                    .unwrap();
                let draws = cloud_points(&stage, mob).expect("finite affine dot placement");
                assert_eq!(draws[0].center, center, "{name}");
                assert_eq!(draws[0].radius, f64::from(0.45f32), "{name}");
                let mut renderer = RetainedFrameRenderer::new(config(threads)).unwrap();
                renderer.render_with_camera(&stage, &camera).unwrap();
                assert_eq!(
                    renderer.frame().as_bytes(),
                    reference.frame().as_bytes(),
                    "{name}, {threads} threads"
                );
                // A readback changes the representation to world-space f32
                // points. These exact coordinates isolate radius authority
                // from the unrelated f64-to-f32 coordinate roundoff.
                stage.bake_placement(mob).unwrap();
                renderer.render_with_camera(&stage, &camera).unwrap();
                assert_eq!(
                    renderer.frame().as_bytes(),
                    reference.frame().as_bytes(),
                    "{name}, baked, {threads} threads"
                );
            }
        }
    }

    #[test]
    fn camera_route_renders_image_pixels_and_interns_repeated_resources() {
        let camera = camera();
        let pixels = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let mut stage = Stage::new();
        let first = stage.add(image_quad(&camera, pixels.clone()));
        stage.add_to_scene(first).expect("first image root");
        let second = stage.add(image_quad(&camera, pixels));
        stage.add_to_scene(second).expect("second image root");
        let mut renderer = RetainedFrameRenderer::new(config(1)).expect("valid renderer");
        renderer
            .render_with_camera(&stage, &camera)
            .expect("production image frame");
        assert_eq!(
            renderer.plan().images().len(),
            1,
            "identical descriptors and bytes share one retained texture"
        );
        let red = pixel(renderer.frame(), 8, 4);
        let green = pixel(renderer.frame(), 24, 4);
        let blue = pixel(renderer.frame(), 8, 13);
        let white = pixel(renderer.frame(), 24, 13);
        assert!(red[0] > 0.8 && red[1] < 0.1 && red[2] < 0.1);
        assert!(green[0] < 0.1 && green[1] > 0.8 && green[2] < 0.1);
        assert!(blue[0] < 0.1 && blue[1] < 0.1 && blue[2] > 0.8);
        assert!(white[0] > 0.8 && white[1] > 0.8 && white[2] > 0.8);
        let changed = ImageResource::rgba8(
            2,
            2,
            [255, 255, 0, 255].repeat(4),
            ImageColorSpace::Linear,
            ImageSampler::default(),
        )
        .expect("replacement image");
        assert!(
            stage
                .set_image_resource(second, Some(changed.clone()))
                .unwrap()
        );
        renderer
            .render_with_camera(&stage, &camera)
            .expect("replacement image frame");
        assert_eq!(renderer.plan().images().len(), 2);
        let yellow = pixel(renderer.frame(), 16, 9);
        assert!(yellow[0] > 0.8 && yellow[1] > 0.8 && yellow[2] < 0.1);
        assert!(stage.set_image_resource(first, Some(changed)).unwrap());
        renderer
            .render_with_camera(&stage, &camera)
            .expect("deduplicated replacement image frame");
        assert_eq!(
            renderer.plan().images().len(),
            1,
            "textures absent from the current frame are not retained indefinitely"
        );
    }
    #[test]
    fn malformed_surface_resolution_refuses_before_publishing_a_frame() {
        let camera = camera();
        let mut stage = Stage::new();
        let mob = stage.add(surface((3, 2)));
        stage.add_to_scene(mob).expect("live root");
        let mut renderer = RetainedFrameRenderer::new(config(1)).expect("valid renderer");
        let before = renderer.frame().as_bytes().to_vec();
        assert!(matches!(
            renderer.render_with_camera(&stage, &camera),
            Err(RetainedFrameRendererError::InvalidPrimitive {
                reason: "surface resolution does not match record count",
                ..
            })
        ));
        assert_eq!(renderer.frame().as_bytes(), before);
    }

    #[test]
    fn planar_pixel_identity_tracks_changes_not_just_tile_hits() {
        for threads in [1, 4, 16] {
            let mut stage = Stage::new();
            let mob = stage.add(vector());
            stage.add_to_scene(mob).unwrap();
            let mut renderer = RetainedFrameRenderer::new(config(threads)).unwrap();
            let check = |renderer: &mut RetainedFrameRenderer,
                         stage: &Stage,
                         revision: u64,
                         reused: bool| {
                let stats = renderer.render(stage, revision).unwrap();
                assert_eq!(renderer.last_frame_reused(), reused);
                let mut cold = RetainedFrameRenderer::new(renderer.config()).unwrap();
                cold.render(stage, revision).unwrap();
                assert_eq!(renderer.frame().as_bytes(), cold.frame().as_bytes());
                stats
            };
            check(&mut renderer, &stage, 0, false);
            check(&mut renderer, &stage, 0, true);
            stage.shift(mob, [0.75, 0.0, 0.0]);
            check(&mut renderer, &stage, 0, false);
            check(&mut renderer, &stage, 0, true);

            // Removal empties the last occupied tiles. There can be zero
            // misses although the entire visible object just disappeared.
            stage.remove_from_scene(mob);
            let cleared = check(&mut renderer, &stage, 0, false);
            assert_eq!(cleared.cache.misses, 0);
            assert!(cleared.cache.empty > 0);
            check(&mut renderer, &stage, 0, true);
            renderer.set_background(LinearRgba {
                r: 0.2,
                g: 0.1,
                b: 0.0,
                a: 1.0,
            });
            check(&mut renderer, &stage, 0, false);
            check(&mut renderer, &stage, 0, true);
            check(&mut renderer, &stage, 1, false);
            check(&mut renderer, &stage, 1, true);

            stage.add_to_scene(mob).unwrap();
            check(&mut renderer, &stage, 1, false);
            let camera = camera();
            renderer.render_with_camera(&stage, &camera).unwrap();
            assert!(!renderer.last_frame_reused());
            renderer.render_with_camera(&stage, &camera).unwrap();
            assert!(renderer.last_frame_reused());
            check(&mut renderer, &stage, 1, false);
            check(&mut renderer, &stage, 1, true);
        }
    }

    #[test]
    fn planar_pixel_identity_checks_live_views_and_retires_failed_renders() {
        let mut stage = Stage::new();
        let mob = stage.add(vector());
        stage.add_to_scene(mob).unwrap();
        let mut renderer = RetainedFrameRenderer::new(config(4)).unwrap();
        renderer.render(&stage, 0).unwrap();
        renderer.render(&stage, 0).unwrap();
        assert!(renderer.last_frame_reused());
        let before = renderer.frame().as_bytes().to_vec();
        let view = stage
            .get_mut(mob)
            .unwrap()
            .buffer
            .export_field_view("fill_rgba", true)
            .unwrap();
        for index in 0..3 {
            assert!(view.write_foreign(index, "fill_rgba", &[1.0, 0.0, 0.0, 0.8]));
        }
        renderer.render(&stage, 0).unwrap();
        assert!(!renderer.last_frame_reused());
        assert_ne!(renderer.frame().as_bytes(), before);
        let mut cold = RetainedFrameRenderer::new(config(1)).unwrap();
        cold.render(&stage, 0).unwrap();
        assert_eq!(renderer.frame().as_bytes(), cold.frame().as_bytes());
        drop(view);
        renderer.render(&stage, 0).unwrap();
        renderer.render(&stage, 0).unwrap();
        assert!(renderer.last_frame_reused());
        // The planar route explicitly refuses surface primitives. Retire the
        // proof even when admission fails before overwriting any raw pixels.
        let surface = stage.add(surface((2, 2)));
        stage.add_to_scene(surface).unwrap();
        assert!(matches!(
            renderer.render(&stage, 0),
            Err(RetainedFrameRendererError::CameraRequired {
                program: ProgramKind::Surface,
            })
        ));
        assert!(!renderer.last_frame_reused());
        stage.remove_from_scene(surface);
        renderer.render(&stage, 0).unwrap();
        assert!(!renderer.last_frame_reused());
        renderer.render(&stage, 0).unwrap();
        assert!(renderer.last_frame_reused());
    }

    #[test]
    fn unchanged_planar_frames_publish_the_retained_raster_without_rasterizing() {
        for threads in [1, 4, 16] {
            let mut stage = Stage::new();
            let mob = stage.add(vector());
            stage.add_to_scene(mob).unwrap();
            let mut renderer = RetainedFrameRenderer::new(config(threads)).unwrap();
            let first = renderer.render(&stage, 0).unwrap();
            assert!(!renderer.last_frame_reused());
            let warm_allocations = renderer.allocation_stats();
            assert!(warm_allocations.heap_allocs_this_frame > 0);
            let bits = renderer.frame().as_bytes().to_vec();
            let serial = renderer.cache().serial();
            let drawn = first.cache.hits + first.cache.misses + first.cache.poisoned;
            assert!(drawn > 0, "the vector covers no tile");

            // A static wait: each identical capture is the retained raster.
            // Rendering a tile advances the cache serial; these frames don't.
            for _ in 0..3 {
                let stats = renderer.render(&stage, 0).unwrap();
                assert!(renderer.last_frame_reused());
                assert_eq!(renderer.cache().serial(), serial, "rasterized again");
                assert_eq!(
                    stats.cache,
                    crate::CacheStats {
                        hits: drawn,
                        misses: 0,
                        poisoned: 0,
                        empty: first.cache.empty,
                    }
                );
                assert_eq!(stats.raster, crate::AaStats::default());
                assert_eq!(renderer.frame().as_bytes(), bits);
                assert_eq!(
                    renderer.allocation_stats(),
                    AllocStats {
                        heap_allocs_this_frame: 0,
                        ..warm_allocations
                    },
                    "a reused frame must start a new ledger without discarding its buffers"
                );
            }

            // The skipped frames leave the tile cache resumable: the next
            // change rasterizes again and matches a cold render, and so do a
            // new camera revision and a return to the static state.
            let cold_bits = |stage: &Stage, revision: u64| {
                let mut cold = RetainedFrameRenderer::new(config(threads)).unwrap();
                cold.render(stage, revision).unwrap();
                cold.frame().as_bytes().to_vec()
            };
            stage.shift(mob, [0.75, 0.0, 0.0]);
            let moved = renderer.render(&stage, 0).unwrap();
            assert!(!renderer.last_frame_reused());
            assert!(moved.cache.misses > 0);
            assert_ne!(renderer.cache().serial(), serial);
            assert_eq!(renderer.frame().as_bytes(), cold_bits(&stage, 0));
            renderer.render(&stage, 1).unwrap();
            assert!(!renderer.last_frame_reused());
            assert_eq!(renderer.frame().as_bytes(), cold_bits(&stage, 1));
            stage.shift(mob, [-0.75, 0.0, 0.0]);
            renderer.render(&stage, 1).unwrap();
            assert!(!renderer.last_frame_reused());
            let returned = cold_bits(&stage, 1);
            assert_eq!(renderer.frame().as_bytes(), returned);
            renderer.render(&stage, 1).unwrap();
            assert!(renderer.last_frame_reused());
            assert_eq!(renderer.frame().as_bytes(), returned);

            // A reused frame must not disable accounting for later work.
            // Grow the draw working set beyond its one-object warm-up, then
            // require real pool growth and cold-render equality before reuse.
            for _ in 0..64 {
                let extra = stage.add(vector());
                stage.add_to_scene(extra).unwrap();
            }
            renderer.render(&stage, 1).unwrap();
            let growth = renderer.allocation_stats();
            assert!(growth.heap_allocs_this_frame > 0);
            assert!(growth.arena_buffer_bytes > warm_allocations.arena_buffer_bytes);
            assert!(!renderer.last_frame_reused());
            assert_eq!(renderer.frame().as_bytes(), cold_bits(&stage, 1));
            renderer.render(&stage, 1).unwrap();
            assert!(renderer.last_frame_reused());
            assert_eq!(
                renderer.allocation_stats(),
                AllocStats {
                    heap_allocs_this_frame: 0,
                    ..growth
                }
            );
        }
    }

    #[test]
    fn synchronous_planar_frames_reuse_their_workers_and_compiler_tables() {
        for threads in [1, 4, 16] {
            let mut stage = Stage::new();
            let mob = stage.add(vector());
            stage.add_to_scene(mob).unwrap();
            let mut renderer = RetainedFrameRenderer::new(config(threads)).unwrap();
            assert_eq!(renderer.raster_team_stats(), RasterTeamStats::default());
            renderer.render(&stage, 0).unwrap();
            let workers = renderer.raster_team.as_ref().unwrap().worker_ids();
            let pieces = renderer.mono.pieces().as_ptr();
            let band_bytes = renderer.raster_team_stats().band_buffer_bytes;
            assert_eq!(band_bytes, if threads == 1 { 0 } else { 32 * 18 * 8 });

            let mut oracle = RetainedFrameRenderer::new(config(1)).unwrap();
            for frame in 1..=300 {
                stage.shift(mob, [if frame % 2 == 0 { -0.25 } else { 0.25 }, 0.0, 0.0]);
                renderer.render(&stage, 0).unwrap();
                oracle.render(&stage, 0).unwrap();
                assert_eq!(renderer.frame().as_bytes(), oracle.frame().as_bytes());
                assert_eq!(renderer.plan().stats().shapes_compiled, 0);
                assert_eq!(renderer.mono.pieces().as_ptr(), pieces);
                assert_eq!(renderer.raster_team.as_ref().unwrap().worker_ids(), workers);
                assert_eq!(
                    renderer.raster_team_stats(),
                    RasterTeamStats {
                        workers_spawned: if threads == 1 { 0 } else { threads },
                        frames_completed: frame + 1,
                        band_buffer_bytes: band_bytes,
                    }
                );
                // A subsequent static frame neither dispatches workers nor
                // reallocates/clones the retained compiler tables.
                renderer.render(&stage, 0).unwrap();
                assert!(renderer.last_frame_reused());
                assert_eq!(renderer.raster_team_stats().frames_completed, frame + 1);
                assert_eq!(renderer.mono.pieces().as_ptr(), pieces);
                assert_eq!(renderer.allocation_stats().heap_allocs_this_frame, 0);
            }
        }
    }

    #[test]
    fn synchronous_planar_worker_failure_restores_tables_and_keeps_prior_pixels() {
        let mut stage = Stage::new();
        let mob = stage.add(vector());
        stage.add_to_scene(mob).unwrap();
        let mut renderer = RetainedFrameRenderer::new(config(4)).unwrap();
        renderer.render(&stage, 0).unwrap();
        let before = renderer.frame().as_bytes().to_vec();
        let pieces = renderer.mono.pieces().as_ptr();
        let workers = renderer.raster_team.as_ref().unwrap().worker_ids();
        stage.shift(mob, [0.75, 0.0, 0.0]);
        renderer.raster_team.as_ref().unwrap().panic_next_frame();
        assert!(matches!(
            renderer.render(&stage, 0),
            Err(RetainedFrameRendererError::RasterWorkerPanicked)
        ));
        assert_eq!(renderer.frame().as_bytes(), before);
        assert!(!renderer.last_frame_reused());
        assert_eq!(renderer.plan().stats().shapes_reused, 1);
        assert_eq!(renderer.mono.pieces().as_ptr(), pieces);
        assert_eq!(renderer.raster_team_stats().frames_completed, 1);
        renderer.render(&stage, 0).unwrap();
        let mut oracle = RetainedFrameRenderer::new(config(1)).unwrap();
        oracle.render(&stage, 0).unwrap();
        assert_eq!(renderer.frame().as_bytes(), oracle.frame().as_bytes());
        assert_eq!(renderer.raster_team_stats().frames_completed, 2);
        assert_eq!(renderer.raster_team.as_ref().unwrap().worker_ids(), workers);

        // Visiting the camera route must not retire the planar workers, but
        // its pixels invalidate the old planar surface-resume proof.
        renderer.render_with_camera(&stage, &camera()).unwrap();
        renderer.render(&stage, 0).unwrap();
        assert_eq!(renderer.frame().as_bytes(), oracle.frame().as_bytes());
        assert_eq!(renderer.raster_team.as_ref().unwrap().worker_ids(), workers);
        assert_eq!(renderer.raster_team_stats().frames_completed, 4);
    }

    #[test]
    fn static_camera_pixels_are_reused_without_an_extra_frame_owner() {
        let camera = camera();
        let mut stage = Stage::new();
        for object in [vector(), surface((2, 2)), dot_cloud(), triangle_mesh()] {
            let mob = stage.add(object);
            stage.add_to_scene(mob).unwrap();
        }
        let expected = fresh_camera_bits(&stage, &camera);
        for threads in [1, 4, 16] {
            let mut renderer = RetainedFrameRenderer::new(config(threads)).unwrap();
            let prepared = renderer.prepare_with_camera(&stage, &camera).unwrap();
            assert!(prepared.same_capture(&prepared.clone()));
            renderer.render_with_camera(&stage, &camera).unwrap();
            assert!(!renderer.last_camera_frame_reused());
            assert!(!renderer.last_frame_reused());
            let storage = renderer.frame().as_bytes().as_ptr();
            let owners = Arc::strong_count(&prepared.projection);
            for _ in 0..4 {
                renderer.render_with_camera(&stage, &camera).unwrap();
                assert!(renderer.last_camera_frame_reused());
                assert!(renderer.last_frame_reused());
                assert_eq!(renderer.frame().as_bytes(), expected);
                assert_eq!(renderer.frame().as_bytes().as_ptr(), storage);
                assert_eq!(Arc::strong_count(&prepared.projection), owners);
                assert_eq!(renderer.raster_team_stats().frames_completed, 1);
            }
        }
    }

    #[test]
    fn camera_pixel_reuse_observes_live_scene_and_foreign_view_changes() {
        let camera = camera();
        let mut stage = Stage::new();
        let vector = stage.add(vector());
        let surface = stage.add(surface((2, 2)));
        let image = stage.add(image_quad(&camera, [80, 20, 10, 255].repeat(4)));
        for mob in [image, vector, surface] {
            stage.add_to_scene(mob).unwrap();
        }
        let mut renderer = RetainedFrameRenderer::new(config(4)).unwrap();
        renderer.render_with_camera(&stage, &camera).unwrap();
        for step in 0..6 {
            renderer.render_with_camera(&stage, &camera).unwrap();
            assert!(renderer.last_camera_frame_reused());
            match step {
                0 => {
                    stage.shift(vector, [0.5, 0.0, 0.0]);
                }
                1 => {
                    stage.set_shading(surface, [0.2, 0.4, 0.1], false);
                }
                2 => {
                    stage.get_mut(vector).unwrap().buffer.write_range(
                        "fill_rgba",
                        0,
                        &[0.8, 0.1, 0.4, 0.7].repeat(3),
                    );
                }
                3 => {
                    stage.bring_to_front(vector).unwrap();
                }
                4 => {
                    let resource = ImageResource::rgba8(
                        2,
                        2,
                        [10, 90, 20, 255].repeat(4),
                        ImageColorSpace::Linear,
                        ImageSampler::default(),
                    )
                    .unwrap();
                    stage.set_image_resource(image, Some(resource)).unwrap();
                }
                _ => {
                    stage
                        .set_placement(surface, Placement::from_translation([1.0, 0.0, 0.0]))
                        .unwrap();
                }
            }
            renderer.render_with_camera(&stage, &camera).unwrap();
            assert!(!renderer.last_camera_frame_reused());
            assert_eq!(
                renderer.frame().as_bytes(),
                fresh_camera_bits(&stage, &camera)
            );
        }
        let view = stage
            .get_mut(surface)
            .unwrap()
            .buffer
            .export_field_view("rgba", true)
            .unwrap();
        for _ in 0..2 {
            renderer.render_with_camera(&stage, &camera).unwrap();
            assert!(!renderer.last_camera_frame_reused());
        }
        for record in 0..4 {
            assert!(view.write_foreign(record, "rgba", &[0.0, 1.0, 0.0, 1.0]));
        }
        renderer.render_with_camera(&stage, &camera).unwrap();
        assert!(!renderer.last_camera_frame_reused());
        assert_eq!(
            renderer.frame().as_bytes(),
            fresh_camera_bits(&stage, &camera)
        );
        drop(view);
        renderer.render_with_camera(&stage, &camera).unwrap();
        renderer.render_with_camera(&stage, &camera).unwrap();
        assert!(renderer.last_camera_frame_reused());
    }

    #[test]
    fn camera_pixels_key_the_rendered_capture_not_the_last_prepared_capture() {
        let base = camera();
        let mut stage = Stage::new();
        let mob = stage.add(vector());
        stage.add_to_scene(mob).unwrap();
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        renderer.render_with_camera(&stage, &base).unwrap();
        let original = renderer.frame().as_bytes().to_vec();
        let changed = Camera::new(CameraConfig {
            resolution: (32, 18),
            background: LinearRgba {
                r: 0.3,
                g: 0.1,
                b: 0.2,
                a: 1.0,
            },
            ..CameraConfig::default()
        })
        .unwrap();
        assert_eq!(base.revision(), changed.revision());
        let a = renderer.prepare_with_camera(&stage, &base).unwrap();
        let b = renderer.prepare_with_camera(&stage, &changed).unwrap();
        assert!(!a.same_capture(&b));
        assert_eq!(renderer.frame().as_bytes(), original);
        renderer.render_with_camera(&stage, &changed).unwrap();
        assert!(!renderer.last_camera_frame_reused());
        assert_eq!(
            renderer.frame().as_bytes(),
            fresh_camera_bits(&stage, &changed)
        );
        assert_ne!(renderer.frame().as_bytes(), original);
        renderer.render_with_camera(&stage, &changed).unwrap();
        assert!(renderer.last_camera_frame_reused());

        renderer.render(&stage, changed.revision()).unwrap();
        assert!(!renderer.last_camera_frame_reused());
        renderer.render_with_camera(&stage, &changed).unwrap();
        assert!(!renderer.last_camera_frame_reused());
        assert_eq!(
            renderer.frame().as_bytes(),
            fresh_camera_bits(&stage, &changed)
        );

        let invalid_layout = Camera::new(CameraConfig {
            resolution: (24, 24),
            ..CameraConfig::default()
        })
        .unwrap();
        assert!(
            renderer
                .render_with_camera(&stage, &invalid_layout)
                .is_err()
        );
        assert!(!renderer.last_camera_frame_reused());
        renderer.render_with_camera(&stage, &changed).unwrap();
        assert!(!renderer.last_camera_frame_reused());
        assert_eq!(
            renderer.frame().as_bytes(),
            fresh_camera_bits(&stage, &changed)
        );
    }

    #[test]
    fn cached_camera_pixels_never_hide_invalid_live_records() {
        let camera = camera();
        let mut stage = Stage::new();
        let mob = stage.add(vector());
        stage.add_to_scene(mob).unwrap();
        let mut renderer = RetainedFrameRenderer::new(config(1)).unwrap();
        renderer.render_with_camera(&stage, &camera).unwrap();
        renderer.render_with_camera(&stage, &camera).unwrap();
        assert!(renderer.last_camera_frame_reused());
        let before = renderer.frame().as_bytes().to_vec();
        stage
            .get_mut(mob)
            .unwrap()
            .buffer
            .write(1, "point", &[f32::NAN, 1.25, 0.0]);
        assert!(renderer.render_with_camera(&stage, &camera).is_err());
        assert!(!renderer.last_camera_frame_reused());
        assert_eq!(renderer.frame().as_bytes(), before);
        stage
            .get_mut(mob)
            .unwrap()
            .buffer
            .write(1, "point", &[0.5, 1.75, 0.0]);
        renderer.render_with_camera(&stage, &camera).unwrap();
        assert!(!renderer.last_camera_frame_reused());
        assert_eq!(
            renderer.frame().as_bytes(),
            fresh_camera_bits(&stage, &camera)
        );
        renderer.render_with_camera(&stage, &camera).unwrap();
        assert!(renderer.last_camera_frame_reused());
    }
}

#[cfg(test)]
#[path = "retained_texture_tests.rs"]
mod texture_tests;
