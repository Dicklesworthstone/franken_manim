//! Observational in-memory capture over Marionette and Lumen.
//!
//! The caller freezes the Python family graph before this boundary. Native
//! entries are copied by value into a private Stage: capture never adopts a
//! proxy, advances a clock, invokes an updater, or opens an output generation.

#[path = "portal_capture_output.rs"]
mod output;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use fmn_core::color::Srgb;
use fmn_frame::{FrameBuffer, FrameLayout, PixelFormat};
use fmn_mobject::{FrozenRenderState, ImageResource, Mob, Mobject, Stage};
use fmn_render::{
    Camera, EngineIdentity, FrameConfig, RetainedFrameRenderer, RetainedFrameRendererConfig,
    ScreenMap, Tiling, Viewport,
};
use fmn_scene::studio_bridge::FramePacket;
use fmn_studio::{TerminalPreview, TerminalProtocol, TuiLimits};
use pyo3::prelude::*;
#[cfg(any(test, feature = "gauntlet"))]
use pyo3::types::PyDictMethods;
use pyo3::types::{PyBytes, PyList};

use crate::{
    BridgeMobject, PyCameraCore, PyCameraFrameCore, PyRuntimeError, PyValueError, StaleHandleError,
    native_error, stage_error,
};

const MAX_NODES: usize = 16_384;
const MAX_EDGES: usize = 131_072;
const MAX_RECORD_BYTES: usize = 256 * 1024 * 1024;
const MAX_PIXELS: u64 = 16_777_216;

/// One camera's latest sampled image, awaiting a pixel consumer. The retained
/// state has no updater callbacks or Python objects, so it cannot keep a Scene
/// alive through one of its own updater closures.
pub(crate) type ReadbackSlot = Rc<RefCell<Option<Arc<PendingCapture>>>>;

/// Native handle dependencies of a sampled readback. This copyable descriptor
/// can enter a pure renderer's final-sample closure without retaining a Python
/// object, a readback slot or the source Scene.
#[derive(Clone, Copy)]
pub(crate) struct ReadbackDependencies {
    frame_mob: Option<Mob>,
    light_mob: Option<Mob>,
}

impl ReadbackDependencies {
    pub(crate) fn freeze_stage(&self, stage: &Stage) -> FrozenRenderState {
        self.freeze_stage_with_render_light(stage, None)
    }

    /// Freeze one shared sample for file output and lazy readback. A distinct
    /// output light joins the camera dependencies without becoming a draw root.
    pub(crate) fn freeze_stage_with_render_light(
        &self,
        stage: &Stage,
        render_light: Option<Mob>,
    ) -> FrozenRenderState {
        if let Some(render_light) = render_light {
            return match (self.frame_mob, self.light_mob) {
                (Some(frame), Some(light)) => {
                    stage.freeze_visible_render_state_with_auxiliary(&[frame, light, render_light])
                }
                (Some(mob), None) | (None, Some(mob)) => {
                    stage.freeze_visible_render_state_with_auxiliary(&[mob, render_light])
                }
                (None, None) => stage.freeze_visible_render_state_with_auxiliary(&[render_light]),
            };
        }
        match (self.frame_mob, self.light_mob) {
            (Some(frame), Some(light)) => {
                stage.freeze_visible_render_state_with_auxiliary(&[frame, light])
            }
            (Some(mob), None) | (None, Some(mob)) => {
                stage.freeze_visible_render_state_with_auxiliary(&[mob])
            }
            (None, None) => stage.freeze_visible_render_state(),
        }
    }

    pub(crate) fn freeze_packet(&self, packet: FramePacket) -> FrozenRenderState {
        match (self.frame_mob, self.light_mob) {
            (Some(frame), Some(light)) => {
                packet.into_visible_render_state_with_auxiliary(&[frame, light])
            }
            (Some(mob), None) | (None, Some(mob)) => {
                packet.into_visible_render_state_with_auxiliary(&[mob])
            }
            (None, None) => packet.into_visible_render_state(),
        }
    }
}

pub(crate) struct PendingCapture {
    state: FrozenRenderState,
    camera: Camera,
    frame_points: Option<(Mob, [[f64; 3]; 5])>,
    light_mob: Option<Mob>,
    threads: usize,
}

impl PendingCapture {
    fn render(&self) -> PyResult<CameraCapture> {
        let mut stage = self.state.clone().materialize();
        let mut camera = self.camera.clone();
        if let Some((mob, previous)) = self.frame_points {
            // Match the live CameraFrame read protocol, including the f32
            // placement bake. Only this private captured arena is modified.
            stage.bake_placement(mob).map_err(stage_error)?;
            let points: [[f64; 3]; 5] = stage
                .get_points(mob)
                .ok_or_else(|| StaleHandleError::new_err("captured camera frame is stale"))?
                .try_into()
                .map_err(|_| PyValueError::new_err("CameraFrame requires five control points"))?;
            *camera.frame_mut() =
                PyCameraFrameCore::frame_for_points(camera.frame(), Some(previous), points)?;
        }
        if let Some(mob) = self.light_mob {
            if !stage.contains(mob) {
                return Err(StaleHandleError::new_err("captured camera light is stale"));
            }
            camera
                .set_light_source_position(stage.get_center(mob))
                .map_err(native_error)?;
        }
        CameraCapture::render_stage(&stage, &camera, self.threads)
    }
}

/// Camera configuration frozen while the Scene is released to its host. The
/// next capture adds immutable geometry, before finish/remover callbacks run.
pub(crate) struct SceneCapture {
    pub(crate) slot: ReadbackSlot,
    pub(crate) camera: Camera,
    pub(crate) frame_points: Option<(Mob, [[f64; 3]; 5])>,
    pub(crate) light_mob: Option<Mob>,
    pub(crate) threads: usize,
}

impl SceneCapture {
    fn dependencies(&self) -> ReadbackDependencies {
        ReadbackDependencies {
            frame_mob: self.frame_points.map(|(mob, _)| mob),
            light_mob: self.light_mob,
        }
    }

    fn publish(&self, state: FrozenRenderState) {
        *self.slot.borrow_mut() = Some(Arc::new(PendingCapture {
            state,
            camera: self.camera.clone(),
            frame_points: self.frame_points,
            light_mob: self.light_mob,
            threads: self.threads,
        }));
    }
}

#[derive(Default)]
pub(crate) struct SceneReadback {
    pub(crate) target: Option<SceneCapture>,
}

impl SceneReadback {
    pub(crate) fn required(&self) -> bool {
        self.target.is_some()
    }

    pub(crate) fn dependencies(&self) -> Option<ReadbackDependencies> {
        self.target.as_ref().map(SceneCapture::dependencies)
    }

    pub(crate) fn capture(&self, packet: FramePacket) {
        if let Some(target) = &self.target {
            target.publish(target.dependencies().freeze_packet(packet));
        }
    }

    /// Freeze the sampled picture and camera controls directly on the owner.
    /// Removed objects and replay callbacks never enter this readback state.
    pub(crate) fn capture_stage(&self, stage: &Stage) {
        if let Some(target) = &self.target {
            target.publish(target.dependencies().freeze_stage(stage));
        }
    }

    /// The pure renderer already materializes its last nominal sample on the
    /// owner. Freeze that exact sample without a second animation evaluation.
    pub(crate) fn capture_state(&self, state: FrozenRenderState) {
        if let Some(target) = &self.target {
            target.publish(state);
        }
    }
}

pub(crate) fn take_scene_capture(
    py: Python<'_>,
    slot: &ReadbackSlot,
) -> PyResult<Option<CameraCapture>> {
    let pending = slot.borrow().clone();
    let Some(pending) = pending else {
        return Ok(None);
    };
    // Only callback-free, owned data enters the GIL-free renderer. A refusal
    // preserves both the pending sample and the last successful Python image.
    let image = py.detach(|| pending.render())?;
    let mut current = slot.borrow_mut();
    if current
        .as_ref()
        .is_some_and(|value| Arc::ptr_eq(value, &pending))
    {
        *current = None;
    }
    Ok(Some(image))
}

/// Immutable RGBA output; no live scene, proxy, callback or renderer is retained.
#[pyclass(frozen, name = "_CameraCapture")]
pub(crate) struct CameraCapture {
    rgba: FrameBuffer,
    width: u32,
    height: u32,
    png: OnceLock<Vec<u8>>,
    image: OnceLock<ImageResource>,
}

/// ModernGL's normalized presentation readback formats. The Reference creates
/// its color attachment as UNORM8, so wider reads convert these same channels;
/// they do not expose an HDR or linear-light intermediate raster.
#[derive(Clone, Copy)]
enum ReadbackDtype {
    Unorm8,
    Float16,
    Float32,
}

impl ReadbackDtype {
    fn parse(dtype: &str) -> PyResult<Self> {
        match dtype {
            "f1" => Ok(Self::Unorm8),
            "f2" => Ok(Self::Float16),
            "f4" => Ok(Self::Float32),
            _ => Err(PyValueError::new_err(
                "camera raw readback dtype must be 'f1', 'f2' or 'f4'",
            )),
        }
    }

    const fn channel_bytes(self) -> usize {
        match self {
            Self::Unorm8 => 1,
            Self::Float16 => 2,
            Self::Float32 => 4,
        }
    }
}

impl CameraCapture {
    /// Reuse this immutable capture as an image or surface texture. A failed
    /// conversion leaves the cache empty; successful consumers share the same
    /// native pixels without encoding, decoding or retaining scene state.
    pub(crate) fn raster_resource(&self) -> PyResult<ImageResource> {
        if let Some(image) = self.image.get() {
            return Ok(image.clone());
        }
        let image = ImageResource::rgba8(
            self.width,
            self.height,
            self.rgba.as_bytes().to_vec(),
            fmn_mobject::ImageColorSpace::Srgb,
            fmn_mobject::ImageSampler::default(),
        )
        .map_err(native_error)?;
        Ok(self.image.get_or_init(|| image).clone())
    }

    /// Fill the already allocated readback. PNG and pixel arrays are top-down;
    /// the Reference's raw framebuffer surface is tightly packed, bottom-up
    /// RGBA with native-endian floats. No color transfer or alpha operation is
    /// repeated while changing the representation.
    fn write_raw_data(&self, dtype: ReadbackDtype, output: &mut [u8]) {
        let row_bytes = self.width as usize * 4;
        let output_row_bytes = row_bytes * dtype.channel_bytes();
        for (source, destination) in self
            .rgba
            .as_bytes()
            .chunks_exact(row_bytes)
            .rev()
            .zip(output.chunks_exact_mut(output_row_bytes))
        {
            match dtype {
                ReadbackDtype::Unorm8 => destination.copy_from_slice(source),
                ReadbackDtype::Float16 => {
                    for (&channel, bytes) in source.iter().zip(destination.chunks_exact_mut(2)) {
                        let value = fmn_frame::half::f16_from_f32(f32::from(channel) / 255.0);
                        bytes.copy_from_slice(&value.to_ne_bytes());
                    }
                }
                ReadbackDtype::Float32 => {
                    for (&channel, bytes) in source.iter().zip(destination.chunks_exact_mut(4)) {
                        bytes.copy_from_slice(&(f32::from(channel) / 255.0).to_ne_bytes());
                    }
                }
            }
        }
    }

    fn render_stage(stage: &Stage, camera: &Camera, threads: usize) -> PyResult<Self> {
        if !(1..=96).contains(&threads) {
            return Err(PyValueError::new_err(
                "camera capture threads must lie in 1..=96",
            ));
        }
        let (width, height) = camera.pixel_shape();
        if u64::from(width) * u64::from(height) > MAX_PIXELS {
            return Err(PyValueError::new_err(
                "camera capture exceeds the 16M-pixel budget",
            ));
        }
        let config = FrameConfig::new(
            Viewport { width, height },
            ScreenMap {
                scale: f64::from(height) / fmn_core::constants::FRAME_HEIGHT,
                origin: [f64::from(width) / 2.0, f64::from(height) / 2.0],
                y_up: true,
            },
            camera.background(),
        )
        .with_aa_policy(camera.aa_policy());
        let mut renderer = RetainedFrameRenderer::new(RetainedFrameRendererConfig {
            frame: config,
            tiling: Tiling::default(),
            engine: EngineIdentity::fast(),
            threads,
        })
        .map_err(native_error)?;
        let planar_policy = fmn_render::PlanarCapturePolicy::for_output(
            (width, height),
            fmn_core::constants::FRAME_HEIGHT,
        )
        .map_err(native_error)?;
        if planar_policy.refusal(stage, camera).is_none() {
            renderer.render(stage, 0).map_err(native_error)?;
        } else {
            renderer
                .render_with_camera(stage, camera)
                .map_err(native_error)?;
        }
        let mut rgba = FrameBuffer::new(
            FrameLayout::tight(PixelFormat::Rgba8, width, height).map_err(native_error)?,
        );
        fmn_frame::convert::rgba16f_to_rgba8(renderer.frame(), &mut rgba).map_err(native_error)?;
        Ok(Self {
            rgba,
            width,
            height,
            png: OnceLock::new(),
            image: OnceLock::new(),
        })
    }
}

fn graph(
    children: &Bound<'_, PyList>,
    roots: &Bound<'_, PyList>,
    count: usize,
) -> PyResult<(Vec<Vec<usize>>, Vec<usize>)> {
    if count > MAX_NODES || children.len() != count || roots.len() > MAX_NODES {
        return Err(PyValueError::new_err(
            "camera capture family exceeds its node budget or has invalid adjacency",
        ));
    }
    let mut adjacency = Vec::with_capacity(count);
    let mut incoming = vec![0usize; count];
    let mut edges = 0usize;
    for row in children.iter() {
        let row = row.cast::<PyList>()?;
        edges = edges
            .checked_add(row.len())
            .ok_or_else(|| PyValueError::new_err("camera capture edge count overflow"))?;
        if edges > MAX_EDGES {
            return Err(PyValueError::new_err(
                "camera capture family exceeds its edge budget",
            ));
        }
        let mut values = Vec::with_capacity(row.len());
        for value in row.iter() {
            let child: usize = value.extract()?;
            if child >= count {
                return Err(PyValueError::new_err(
                    "camera capture child index is out of range",
                ));
            }
            incoming[child] += 1;
            values.push(child);
        }
        adjacency.push(values);
    }
    // Kahn's traversal validates even unreachable nodes supplied to this
    // private-but-callable API. No recursion or native copy precedes it.
    let mut ready: Vec<usize> = incoming
        .iter()
        .enumerate()
        .filter_map(|(index, &degree)| (degree == 0).then_some(index))
        .collect();
    let mut cursor = 0;
    while cursor < ready.len() {
        let node = ready[cursor];
        cursor += 1;
        for &child in &adjacency[node] {
            incoming[child] -= 1;
            if incoming[child] == 0 {
                ready.push(child);
            }
        }
    }
    if ready.len() != count {
        return Err(PyValueError::new_err(
            "camera capture family contains a cycle",
        ));
    }
    let roots: Vec<usize> = roots.extract()?;
    if roots.iter().any(|&root| root >= count) {
        return Err(PyValueError::new_err(
            "camera capture root index is out of range",
        ));
    }
    Ok((adjacency, roots))
}

fn copy_entry(source: &Stage, mob: Mob, target: &mut Stage, bytes: &mut usize) -> PyResult<Mob> {
    let entry = source
        .get(mob)
        .ok_or_else(|| StaleHandleError::new_err("camera capture source no longer resolves"))?;
    *bytes = entry
        .buffer
        .len()
        .checked_mul(entry.buffer.schema().stride())
        .and_then(|lanes| lanes.checked_mul(4))
        .and_then(|size| bytes.checked_add(size))
        .filter(|&size| size <= MAX_RECORD_BYTES)
        .ok_or_else(|| PyValueError::new_err("camera capture exceeds its 256 MiB record budget"))?;
    source.copy_entry_into(mob, target).map_err(stage_error)
}

#[pymethods]
impl CameraCapture {
    #[new]
    #[pyo3(signature = (core, frame, background, light, objects, children, roots, threads=1))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        core: &Bound<'_, PyCameraCore>,
        frame: &Bound<'_, PyCameraFrameCore>,
        background: [f64; 4],
        light: [f64; 3],
        objects: &Bound<'_, PyList>,
        children: &Bound<'_, PyList>,
        roots: &Bound<'_, PyList>,
        threads: usize,
    ) -> PyResult<Self> {
        if !(1..=96).contains(&threads) {
            return Err(PyValueError::new_err(
                "camera capture threads must lie in 1..=96",
            ));
        }
        if !background
            .iter()
            .all(|value| value.is_finite() && (0.0..=1.0).contains(value))
        {
            return Err(PyValueError::new_err(
                "camera background RGBA must be finite in 0..=1",
            ));
        }
        let mut camera = core.try_borrow()?.camera.clone();
        *camera.frame_mut() = frame.try_borrow()?.snapshot(frame.py())?;
        let (width, height) = camera.pixel_shape();
        if u64::from(width) * u64::from(height) > MAX_PIXELS {
            return Err(PyValueError::new_err(
                "camera capture exceeds the 16M-pixel budget",
            ));
        }
        let background = Srgb {
            r: background[0],
            g: background[1],
            b: background[2],
        }
        .to_linear(background[3]);
        camera.set_background(background).map_err(native_error)?;
        camera
            .set_light_source_position(light)
            .map_err(native_error)?;
        let (adjacency, roots) = graph(children, roots, objects.len())?;
        let mut stage = Stage::new();
        let mut handles = Vec::with_capacity(objects.len());
        let mut record_bytes = 0usize;
        for object in objects.iter() {
            let object = object.cast::<BridgeMobject>()?;
            let object = object.try_borrow()?;
            let handle = if let (Some(engine), Some(mob)) = (&object.engine, object.mob) {
                let scene = engine.scene.try_borrow().map_err(|_| {
                    PyRuntimeError::new_err("camera capture cannot read a mutably borrowed Scene")
                })?;
                copy_entry(scene.stage(), mob, &mut stage, &mut record_bytes)?
            } else if let Some(nursery) = &object.nursery {
                copy_entry(&nursery.stage, nursery.root, &mut stage, &mut record_bytes)?
            } else {
                return Err(StaleHandleError::new_err(
                    "camera capture source is uninitialized",
                ));
            };
            handles.push(handle);
        }
        for (parent, children) in adjacency.iter().enumerate() {
            for &child in children {
                stage
                    .attach(handles[parent], handles[child])
                    .map_err(stage_error)?;
            }
        }
        // Camera.capture consumes explicit painter order. Unlike Scene.add it
        // must not re-sort caller-provided roots by their current z_index.
        let slot = stage.add(Mobject::new());
        stage.add_to_scene(slot).map_err(stage_error)?;
        let roots: Vec<Mob> = roots.into_iter().map(|index| handles[index]).collect();
        stage.replace_in_scene(slot, &roots).map_err(stage_error)?;
        Self::render_stage(&stage, &camera, threads)
    }

    #[getter]
    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn pixels<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, self.rgba.as_bytes())
    }

    /// Read the frozen presentation frame in Reference framebuffer row order.
    /// f1 is unsigned normalized bytes; f2/f4 are native-endian IEEE floats in
    /// [0, 1]. The conversion runs without the GIL and writes directly into one
    /// Python-owned immutable allocation, without an intermediate frame copy.
    #[pyo3(signature = (dtype="f1"))]
    fn raw_data<'py>(&self, py: Python<'py>, dtype: &str) -> PyResult<Bound<'py, PyBytes>> {
        let dtype = ReadbackDtype::parse(dtype)?;
        let bytes = self
            .rgba
            .as_bytes()
            .len()
            .checked_mul(dtype.channel_bytes())
            .ok_or_else(|| PyValueError::new_err("camera raw readback size overflow"))?;
        PyBytes::new_with(py, bytes, |output| {
            py.detach(|| self.write_raw_data(dtype, output));
            Ok(())
        })
    }

    /// Encode this immutable snapshot through the owned PNG codec. Lazy caching
    /// avoids encoding at all for array-only clients, or again on redisplay.
    fn png<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        let bytes = self.png.get_or_init(|| {
            fmn_codec::png::encode_rgba8(
                self.width,
                self.height,
                self.rgba.as_bytes(),
                fmn_codec::deflate::CompressionLevel::Default,
            )
        });
        PyBytes::new(py, bytes)
    }

    /// Encode this frozen frame for an explicitly selected terminal protocol.
    /// This returns bytes only: no ambient terminal, file, subprocess or scene
    /// is accessed. Kitty carries the same lossless PNG as `png()`; sixel uses
    /// the Studio encoder's documented 216-color/one-bit-alpha preview palette.
    #[pyo3(signature = (protocol="kitty", *, max_bytes=16_777_216))]
    fn terminal_bytes<'py>(
        &self,
        py: Python<'py>,
        protocol: &str,
        max_bytes: usize,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let protocol = match protocol {
            "kitty" => TerminalProtocol::Kitty,
            "sixel" => TerminalProtocol::Sixel,
            _ => return Err(PyValueError::new_err("protocol must be 'kitty' or 'sixel'")),
        };
        let limits = TuiLimits::default();
        if max_bytes == 0 || max_bytes > limits.max_encoded_bytes {
            return Err(PyValueError::new_err("max_bytes must be in 1..=134217728"));
        }
        if u64::from(self.width) * u64::from(self.height) > limits.max_pixels as u64 {
            return Err(PyValueError::new_err(
                "terminal preview exceeds the 3840x2160 pixel budget",
            ));
        }
        let limits = TuiLimits {
            max_encoded_bytes: max_bytes,
            ..limits
        };
        let bytes = py.detach(|| -> PyResult<Vec<u8>> {
            let encoder = TerminalPreview::new(protocol, limits).map_err(native_error)?;
            let mut bytes = Vec::new();
            match protocol {
                TerminalProtocol::Kitty => {
                    let png = self.png.get_or_init(|| {
                        fmn_codec::png::encode_rgba8(
                            self.width,
                            self.height,
                            self.rgba.as_bytes(),
                            fmn_codec::deflate::CompressionLevel::Default,
                        )
                    });
                    encoder.write_png(&mut bytes, png).map_err(native_error)?;
                }
                TerminalProtocol::Sixel => encoder
                    .write_rgba8(&mut bytes, self.width, self.height, self.rgba.as_bytes())
                    .map_err(native_error)?,
            }
            Ok(bytes)
        })?;
        Ok(PyBytes::new(py, &bytes))
    }

    /// Encode and prepare a native no-clobber PNG without publishing it yet.
    #[pyo3(signature = (destination, threads=1))]
    fn prepare_png(
        &self,
        py: Python<'_>,
        destination: PathBuf,
        threads: usize,
    ) -> PyResult<output::PreparedPng> {
        py.detach(|| output::prepare(&self.rgba, self.width, self.height, destination, threads))
    }

    /// Publish this frozen frame, without recapture or scene lifecycle effects.
    #[pyo3(signature = (destination, threads=1))]
    fn save_png(
        &self,
        py: Python<'_>,
        destination: PathBuf,
        threads: usize,
    ) -> PyResult<(PathBuf, u64, String)> {
        output::save(
            py,
            &self.rgba,
            self.width,
            self.height,
            destination,
            threads,
        )
    }

    /// IPython/Jupyter's image protocol without Pillow, files or a second
    /// renderer. Redisplay cannot run authored callbacks or advance a Scene.
    fn _repr_png_<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        self.png(py)
    }
}

/// Run the installed-wheel camera lifecycle suite through the production portal.
/// Returns the number of cases that exercised live points, rendering and restore.
///
/// # Errors
/// Reports Python initialization errors, failed cases, or an unreadable summary.
#[cfg(any(test, feature = "gauntlet"))]
pub fn run_portal_gauntlet_camera_frame_points() -> Result<u64, String> {
    crate::with_python_test_module("camera frame points", |py, _module, globals| {
        let source = std::ffi::CString::new(concat!(
            include_str!("../tests/camera_frame_lifecycle.py"),
            "\n_result = unittest.TextTestRunner(verbosity=2).run(\n",
            "    unittest.defaultTestLoader.loadTestsFromTestCase(CameraFrameLifecycleTests))\n",
            "assert _result.wasSuccessful(), 'live camera frame geometry acceptance failed'\n",
            "_camera_frame_point_cases = _result.testsRun\n",
        ))
        .map_err(|error| error.to_string())?;
        py.run(source.as_c_str(), Some(globals), Some(globals))
            .inspect_err(|error| error.print(py))
            .map_err(|error| error.to_string())?;
        globals
            .get_item("_camera_frame_point_cases")
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "camera point acceptance summary is absent".to_owned())?
            .extract::<u64>()
            .map_err(|error| error.to_string())
    })
}

/// Exercise last-sample readback through real Scene playback and Lumen.
///
/// # Errors
/// Reports Python initialization, callback, snapshot or pixel mismatches.
#[cfg(any(test, feature = "gauntlet"))]
pub fn run_portal_gauntlet_scene_readback() -> Result<u64, String> {
    crate::with_python_test_module("sampled scene readback", |py, _module, globals| {
        globals
            .set_item(
                "_install_native_readback_updater",
                pyo3::wrap_pyfunction!(_install_native_readback_updater, py)
                    .map_err(|error| error.to_string())?,
            )
            .map_err(|error| error.to_string())?;
        let source = std::ffi::CString::new(include_str!("../tests/camera_readback.py"))
            .map_err(|error| error.to_string())?;
        py.run(source.as_c_str(), Some(globals), Some(globals))
            .inspect_err(|error| error.print(py))
            .map_err(|error| error.to_string())?;
        globals
            .get_item("scene_readback_cases")
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "scene readback acceptance summary is absent".to_owned())?
            .extract::<u64>()
            .map_err(|error| error.to_string())
    })
}

// Embedded acceptance supplies a real native slot without adding an installed
// Python API. Wheel-only execution still runs the public readback cases.
#[cfg(any(test, feature = "gauntlet"))]
#[pyfunction]
#[pyo3(signature = (target, fail_at = 0))]
fn _install_native_readback_updater(
    target: &Bound<'_, BridgeMobject>,
    fail_at: u64,
) -> PyResult<()> {
    let (engine, original) = crate::bound_parts(&target.borrow())?;
    let mut ticks = 0;
    engine
        .borrow_mut()
        .stage_mut()
        .add_try_dt_updater(
            original,
            move |stage, target, dt| {
                if target != original || dt == 0.0 {
                    return Ok(());
                }
                ticks += 1;
                if ticks == fail_at {
                    return Err(fmn_mobject::UpdaterError::callback(
                        "readback native observer",
                        "intentional native updater failure",
                    ));
                }
                stage.shift(target, [1.0, 0.0, 0.0]);
                Ok(())
            },
            false,
        )
        .map_err(native_error)?;
    Ok(())
}

/// Exercise native portal rectangles after constructor hooks, scene adoption,
/// styling, translation, live NumPy writes and immutable frame capture.
/// Returns `(proved_rectangles, rendered_frames, final_raw_digest)`.
///
/// # Errors
/// Reports a portal error, stale geometry admission, changed frozen pixels or
/// thread-dependent rendering through the production retained frame pipeline.
#[cfg(any(test, feature = "gauntlet"))]
pub fn run_portal_gauntlet_rectangle_recovery() -> Result<(u64, u64, String), String> {
    use fmn_render::fill::FillKernel;

    run_portal_recovery(RecoveryFixture {
        name: "portal rectangle recovery",
        setup: c"import numpy as np\nfrom manimlib import Scene, Rectangle, BLUE, WHITE\nscene = Scene()\nshapes = [Rectangle(width=0.28, height=0.08).set_fill(BLUE, 0.8).set_stroke(WHITE, 2).move_to((-2.5 + i * 0.35, 0.5, 0)) for i in range(16)]\nscene.add(*shapes)\npoint_views = [shape.get_points() for shape in shapes]\n",
        frame: FrameConfig::new(
            Viewport {
                width: 96,
                height: 54,
            },
            ScreenMap {
                scale: 6.75,
                origin: [48.0, 27.0],
                y_up: true,
            },
            fmn_core::color::LinearRgba {
                r: 0.04,
                g: 0.04,
                b: 0.06,
                a: 1.0,
            },
        ),
        accepts: |shape, segments, _pieces, map, translate| {
            matches!(
                FillKernel::from_exact_rectangle(shape, segments, map, translate),
                FillKernel::Rect { .. }
            )
        },
    })
}

/// Exercise bounded disc recovery through actual Dot/Circle construction,
/// retained point views, immutable captures and the standard CPU renderer.
/// The two-unit Circle is outside the screen-space approximation budget and
/// must remain general even though its constructor knows it is a circle.
/// Returns `(proved_discs, rendered_frames, final_raw_digest)`.
///
/// # Errors
/// Reports lost view invalidation, unsound shape admission, changed frozen
/// pixels, or worker-count-dependent output.
#[cfg(any(test, feature = "gauntlet"))]
pub fn run_portal_gauntlet_disc_recovery() -> Result<(u64, u64, String), String> {
    use fmn_render::fill::FillKernel;

    run_portal_recovery(RecoveryFixture {
        name: "portal disc recovery",
        setup: c"import numpy as np\nfrom manimlib import Scene, Circle, Dot, BLUE, WHITE\nscene = Scene()\nshapes = [(Dot(radius=0.08) if i % 2 == 0 else Circle(radius=0.08)).set_fill(BLUE, 0.8).set_stroke(WHITE, 2).move_to((-1.05 + i * 0.14, 0, 0)) for i in range(16)]\nshapes.append(Circle(radius=2).set_fill(BLUE, 0.8).move_to((5, 3, 0)))\nscene.add(*shapes)\npoint_views = [shape.get_points() for shape in shapes]\n",
        frame: FrameConfig::new(
            Viewport {
                width: 320,
                height: 180,
            },
            ScreenMap {
                scale: 135.0,
                origin: [160.0, 90.0],
                y_up: true,
            },
            fmn_core::color::LinearRgba {
                r: 0.04,
                g: 0.04,
                b: 0.06,
                a: 1.0,
            },
        ),
        accepts: |shape, segments, _pieces, map, translate| {
            matches!(
                FillKernel::from_bounded_disc(shape, segments, map, translate),
                FillKernel::Disc { .. }
            )
        },
    })
}

/// Exercise exact quadratic-corner recovery through real RoundedRectangle
/// construction and the same live-view lifecycle as rectangle/disc recovery.
/// These corners exceed the circular approximation budget at this screen scale;
/// their authored quadratic curves must be retained in the recovered evaluator.
/// Returns `(proved_rounded_rectangles, rendered_frames, final_raw_digest)`.
///
/// # Errors
/// Reports lost view invalidation, unsound geometry admission, changed frozen
/// pixels, or worker-count-dependent output.
#[cfg(any(test, feature = "gauntlet"))]
pub fn run_portal_gauntlet_rounded_rectangle_recovery() -> Result<(u64, u64, String), String> {
    use fmn_render::fill::QuadraticRoundedRect;

    run_portal_recovery(RecoveryFixture {
        name: "portal quadratic rounded rectangle recovery",
        setup: c"import numpy as np\nfrom manimlib import Scene, RoundedRectangle, Circle, BLUE, WHITE\nscene = Scene()\nshapes = [RoundedRectangle(width=0.38, height=0.22, corner_radius=0.06).set_fill(BLUE, 0.8).set_stroke(WHITE, 2).move_to((-0.78 + (i % 4) * 0.52, -0.45 + (i // 4) * 0.3, 0)) for i in range(16)]\nshapes.append(Circle(radius=0.5).set_fill(BLUE, 0.8).move_to((5, 3, 0)))\nscene.add(*shapes)\npoint_views = [shape.get_points() for shape in shapes]\n",
        frame: FrameConfig::new(
            Viewport {
                width: 320,
                height: 180,
            },
            ScreenMap {
                scale: 135.0,
                origin: [160.0, 90.0],
                y_up: true,
            },
            fmn_core::color::LinearRgba {
                r: 0.04,
                g: 0.04,
                b: 0.06,
                a: 1.0,
            },
        ),
        accepts: |shape, _segments, pieces, _map, _translate| {
            QuadraticRoundedRect::from_shape(shape, pieces).is_some()
        },
    })
}

#[cfg(any(test, feature = "gauntlet"))]
struct RecoveryFixture {
    name: &'static str,
    setup: &'static std::ffi::CStr,
    frame: FrameConfig,
    accepts: fn(
        &fmn_render::table::Shape,
        &[fmn_render::table::Segment],
        &[fmn_render::fill::MonoPiece],
        ScreenMap,
        [f64; 2],
    ) -> bool,
}

#[cfg(any(test, feature = "gauntlet"))]
fn run_portal_recovery(fixture: RecoveryFixture) -> Result<(u64, u64, String), String> {
    use fmn_render::fill::instance_translation;

    crate::with_python_test_module(fixture.name, |py, _module, globals| {
        py.run(fixture.setup, Some(globals), Some(globals))
            .map_err(|error| error.to_string())?;
        let scene = globals
            .get_item("scene")
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("{} scene is absent", fixture.name))?;
        let scene = scene
            .cast::<crate::PyScene>()
            .map_err(|error| error.to_string())?;
        let frame = fixture.frame;
        let mut first_frozen = None;
        let mut first_pixels = Vec::new();
        let mut previous_pixels = Vec::new();
        let mut proved = 0u64;
        let mut frames = 0u64;
        for (mutation, expected) in [(0, 16), (1, 16), (2, 15), (3, 14)] {
            let edit = match mutation {
                0 => c"pass",
                1 => c"for points in point_views:\n    points[:, 0] += np.float32(0.375)",
                2 => c"point_views[0][1, 1] += np.float32(0.25)",
                _ => c"replacement = point_views[1].copy()\nreplacement[:, 0] += np.float32(0.5) * replacement[:, 1]\nshapes[1].set_points(replacement)\npoint_views[1] = shapes[1].get_points()",
            };
            py.run(edit, Some(globals), Some(globals))
                .map_err(|error| error.to_string())?;
            let snapshot = {
                let proxy = scene.borrow();
                let native = proxy.engine.borrow();
                native.stage().snapshot()
            };
            let frozen = snapshot.materialize();
            let mut expected_pixels = Vec::new();
            for threads in [1, 4, 16] {
                let mut renderer = RetainedFrameRenderer::new(RetainedFrameRendererConfig {
                    frame,
                    tiling: Tiling::default(),
                    engine: EngineIdentity::fast(),
                    threads,
                })
                .map_err(|error| error.to_string())?;
                renderer
                    .render(&frozen, 0)
                    .map_err(|error| error.to_string())?;
                let plan = renderer.plan();
                let mono = fmn_render::fill::MonoTable::build(plan, frame.map)
                    .map_err(|error| error.to_string())?;
                let mut admitted = 0;
                for instance in plan.shapes().instances() {
                    if !instance.volatile || !instance.hint_unsafe {
                        return Err(format!(
                            "{} weakened live point-view invalidation",
                            fixture.name
                        ));
                    }
                    let shape = &plan.shapes().shapes()[instance.shape as usize];
                    let start = shape.first_segment as usize;
                    let segments = &plan.segments()[start..start + shape.segment_count as usize];
                    if instance.placement.is_translation()
                        && (fixture.accepts)(
                            shape,
                            segments,
                            mono.pieces_of(instance.shape),
                            frame.map,
                            instance_translation(instance, frame.map),
                        )
                    {
                        admitted += 1;
                    }
                }
                if admitted != expected {
                    return Err(format!(
                        "{} mutation {mutation}: expected {expected} candidates, found {admitted}",
                        fixture.name
                    ));
                }
                let pixels = renderer.frame().as_bytes();
                if threads == 1 {
                    expected_pixels = pixels.to_vec();
                    proved += admitted;
                } else if pixels != expected_pixels {
                    return Err(format!(
                        "{} mutation {mutation}: pixels differ at {threads} threads",
                        fixture.name
                    ));
                }
                frames += 1;
            }
            if mutation == 0 {
                first_frozen = Some(frozen);
                first_pixels = expected_pixels.clone();
            } else if expected_pixels == previous_pixels {
                return Err(format!(
                    "live NumPy mutation {mutation} did not change the rendered frame"
                ));
            }
            previous_pixels = expected_pixels;
        }
        let mut replay = RetainedFrameRenderer::new(RetainedFrameRendererConfig {
            frame,
            tiling: Tiling::default(),
            engine: EngineIdentity::fast(),
            threads: 1,
        })
        .map_err(|error| error.to_string())?;
        replay
            .render(first_frozen.as_ref().expect("first captured frame"), 0)
            .map_err(|error| error.to_string())?;
        if replay.frame().as_bytes() != first_pixels {
            return Err("later live point writes changed an earlier immutable frame".into());
        }
        frames += 1;
        Ok((proved, frames, fmn_hash::sha256(&previous_pixels).to_hex()))
    })
}

/// Evidence from public Python styling through the production retained renderer.
#[cfg(any(test, feature = "gauntlet"))]
#[derive(Debug)]
pub struct PortalStyleRetentionReport {
    /// Public alias, custom accessor and empty-record regression cases.
    pub style_cases: u64,
    /// Outlines reused after styling without reading their point columns.
    pub reused_outlines: u64,
    /// Actual retained frames, including same-invocation cold-render comparisons.
    pub rendered_frames: u64,
    /// Primitives admitted by the production fill-kernel selector.
    pub primitive_candidates: u64,
    /// Point-write transitions that invalidated a previously valid hint.
    pub point_invalidations: u64,
    /// Last standard/certified frame digest, without a reblessed golden.
    pub raw_digest: String,
}

/// Style-only writes preserve compiled outlines, affine placement, authored
/// accessors and live NumPy aliases. Actual point writers still demote hints.
///
/// # Errors
/// Reports changed point geometry, lost retained reuse, disagreement with a
/// fresh renderer of the same state, or a bypassed Python accessor contract.
#[cfg(any(test, feature = "gauntlet"))]
pub fn run_portal_gauntlet_style_retention() -> Result<PortalStyleRetentionReport, String> {
    use fmn_render::fill::{FillKernel, instance_translation};

    crate::with_python_test_module("portal style retention", |py, _module, globals| {
        let suite = std::ffi::CString::new(include_str!("../tests/scalar_style_retention.py"))
            .map_err(|error| error.to_string())?;
        py.run(suite.as_c_str(), Some(globals), Some(globals))
            .map_err(|error| error.to_string())?;
        let mut report = PortalStyleRetentionReport {
            style_cases: globals
                .get_item("scalar_style_cases")
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "style case count is absent".to_owned())?
                .extract::<u64>()
                .map_err(|error| error.to_string())?,
            reused_outlines: 0,
            rendered_frames: 0,
            primitive_candidates: 0,
            point_invalidations: 0,
            raw_digest: String::new(),
        };
        let frame = FrameConfig::new(
            Viewport {
                width: 192,
                height: 108,
            },
            ScreenMap {
                scale: 24.0,
                origin: [96.0, 54.0],
                y_up: true,
            },
            fmn_core::color::LinearRgba {
                r: 0.04,
                g: 0.04,
                b: 0.06,
                a: 1.0,
            },
        );
        for engine in [EngineIdentity::fast(), EngineIdentity::certified()] {
            py.run(c"scene = m.Scene()\nshapes = [m.Rectangle(width=.75, height=.4), m.Circle(radius=.18), m.Dot(radius=.12), m.RoundedRectangle(width=.6, height=.4, corner_radius=.08), m.Square(side_length=.4), m.Rectangle(width=.65, height=.3).rotate(.3).scale(.75)]\nfor i, shape in enumerate(shapes):\n    shape.set_fill(m.BLUE, .8).set_stroke(m.WHITE, 2).shift((-2.5 + i, .125, 0))\nscene.add(*shapes)\n", Some(globals), Some(globals))
                .map_err(|error| error.to_string())?;
            let scene_object = globals
                .get_item("scene")
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "style scene is absent".to_owned())?;
            let scene = scene_object
                .cast::<crate::PyScene>()
                .map_err(|error| error.to_string())?;
            let shapes = globals
                .get_item("shapes")
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "style shapes are absent".to_owned())?;
            let mobs = shapes
                .cast::<PyList>()
                .map_err(|error| error.to_string())?
                .iter()
                .map(|shape| {
                    shape
                        .cast::<BridgeMobject>()
                        .map_err(|error| error.to_string())?
                        .borrow()
                        .mob
                        .ok_or_else(|| "styled shape is detached".to_owned())
                })
                .collect::<Result<Vec<_>, _>>()?;
            let before = {
                let proxy = scene.borrow();
                let native = proxy.engine.borrow();
                mobs.iter()
                    .map(|&mob| {
                        let entry = native.stage().get(mob).expect("adopted style shape");
                        (
                            entry.buffer.field_revision("point"),
                            native.stage().get_points(mob),
                            entry.placement(),
                            native.stage().primitive_hint(mob),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            if before.iter().any(|(_, _, _, hint)| hint.is_none()) {
                return Err("constructor styling discarded a native primitive hint".into());
            }
            let mut renderer = RetainedFrameRenderer::new(RetainedFrameRendererConfig {
                frame,
                tiling: Tiling::default(),
                engine,
                threads: 1,
            })
            .map_err(|error| error.to_string())?;
            let mut previous_pixels = Vec::new();
            for step in 0..4 {
                if step > 0 {
                    globals
                        .set_item("style_step", step)
                        .map_err(|error| error.to_string())?;
                    py.run(c"for shape in shapes:\n    shape.set_stroke(m.RED, width=2 + style_step, opacity=.9)\n    shape.set_fill(m.GREEN if style_step % 2 else m.BLUE, opacity=.5 + .1 * style_step, border_width=.1 * style_step)\n", Some(globals), Some(globals))
                        .map_err(|error| error.to_string())?;
                }
                let frozen = {
                    let proxy = scene.borrow();
                    let native = proxy.engine.borrow();
                    let stage = native.stage();
                    for (&mob, expected) in mobs.iter().zip(&before) {
                        let entry = stage.get(mob).expect("styled shape remains live");
                        let observed = (
                            entry.buffer.field_revision("point"),
                            stage.get_points(mob),
                            entry.placement(),
                            stage.primitive_hint(mob),
                        );
                        if &observed != expected {
                            return Err(format!(
                                "style step {step} changed point geometry, placement or primitive eligibility"
                            ));
                        }
                    }
                    renderer
                        .render(stage, 0)
                        .map_err(|error| error.to_string())?;
                    stage.snapshot().materialize()
                };
                report.rendered_frames += 1;
                let plan = renderer.plan();
                if step > 0 {
                    let stats = plan.stats();
                    if stats.shapes_compiled != 0
                        || stats.shapes_reused != mobs.len()
                        || stats.styles_rebuilt != mobs.len()
                    {
                        return Err(format!(
                            "style step {step} did not retain outlines: {stats:?}"
                        ));
                    }
                    report.reused_outlines +=
                        u64::try_from(stats.shapes_reused).expect("small fixture");
                }
                if step == 0 {
                    for instance in plan.shapes().instances() {
                        let shape = &plan.shapes().shapes()[instance.shape as usize];
                        let start = shape.first_segment as usize;
                        let segments =
                            &plan.segments()[start..start + shape.segment_count as usize];
                        if !instance.hint_unsafe
                            && instance.placement.is_translation()
                            && !matches!(
                                FillKernel::select(
                                    shape,
                                    segments,
                                    frame.map,
                                    instance_translation(instance, frame.map)
                                ),
                                FillKernel::General
                            )
                        {
                            report.primitive_candidates += 1;
                        }
                    }
                }
                // A retained style update must match a cold render of the
                // exact same points, placement and constructor hints. Removing
                // a disc hint instead selects the quadratic approximation of
                // a circle, a different (bounded-error) geometry contract.
                let mut baseline = RetainedFrameRenderer::new(RetainedFrameRendererConfig {
                    frame,
                    tiling: Tiling::default(),
                    engine,
                    threads: 4,
                })
                .map_err(|error| error.to_string())?;
                baseline
                    .render(&frozen, 0)
                    .map_err(|error| error.to_string())?;
                report.rendered_frames += 1;
                let pixels = renderer.frame().as_bytes();
                if pixels != baseline.frame().as_bytes() {
                    let changed = pixels
                        .iter()
                        .zip(baseline.frame().as_bytes())
                        .filter(|(a, b)| a != b)
                        .count();
                    return Err(format!(
                        "{engine:?} style step {step}: retained/cold frames differ in {changed} channels"
                    ));
                }
                if step > 0 && pixels == previous_pixels {
                    return Err(format!(
                        "style step {step} did not change rendered color or width"
                    ));
                }
                previous_pixels = pixels.to_vec();
            }
            py.run(
                c"point_view = shapes[0].get_points()\npoint_view[1, 1] += np.float32(.375)\n",
                Some(globals),
                Some(globals),
            )
            .map_err(|error| error.to_string())?;
            {
                let proxy = scene.borrow();
                let native = proxy.engine.borrow();
                if native.stage().primitive_hint(mobs[0]).is_some() {
                    return Err("a live point writer retained its primitive hint".into());
                }
                renderer
                    .render(native.stage(), 0)
                    .map_err(|error| error.to_string())?;
                if renderer.plan().stats().shapes_reused >= mobs.len()
                    || renderer.frame().as_bytes() == previous_pixels
                {
                    return Err(
                        "a live point write failed to invalidate retained geometry and pixels"
                            .into(),
                    );
                }
            }
            report.point_invalidations += 1;
            report.rendered_frames += 1;
            report.raw_digest = fmn_hash::sha256(renderer.frame().as_bytes()).to_hex();
        }
        if report.primitive_candidates < 4 {
            return Err("native portal primitives never reached specialized fill kernels".into());
        }
        Ok(report)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn presentation_fixture() -> CameraCapture {
        let mut rgba = FrameBuffer::new(FrameLayout::tight(PixelFormat::Rgba8, 2, 2).unwrap());
        rgba.plane_mut(0).copy_from_slice(&[
            0, 85, 170, 255, 255, 0, 0, 128, 1, 64, 127, 192, 254, 255, 128, 0,
        ]);
        CameraCapture {
            rgba,
            width: 2,
            height: 2,
            png: OnceLock::new(),
            image: OnceLock::new(),
        }
    }

    #[test]
    fn raw_readback_preserves_bottom_up_rgba_and_normalized_float_widths() {
        let capture = presentation_fixture();
        let expected = [
            1, 64, 127, 192, 254, 255, 128, 0, 0, 85, 170, 255, 255, 0, 0, 128,
        ];
        let mut bytes = [0_u8; 16];
        capture.write_raw_data(ReadbackDtype::Unorm8, &mut bytes);
        assert_eq!(bytes, expected);

        // Independent IEEE binary16 witnesses for the rational UNORM8 values.
        let expected_half = [
            0x1c04, 0x3404, 0x37f8, 0x3a06, 0x3bf8, 0x3c00, 0x3804, 0, 0, 0x3555, 0x3955, 0x3c00,
            0x3c00, 0, 0, 0x3804,
        ];
        let mut halves = [0_u8; 32];
        capture.write_raw_data(ReadbackDtype::Float16, &mut halves);
        for (bytes, expected) in halves.chunks_exact(2).zip(expected_half) {
            assert_eq!(u16::from_ne_bytes(bytes.try_into().unwrap()), expected);
        }
        let mut floats = [0_u8; 64];
        capture.write_raw_data(ReadbackDtype::Float32, &mut floats);
        for (bytes, channel) in floats.chunks_exact(4).zip(expected) {
            let value = f32::from_ne_bytes(bytes.try_into().unwrap());
            let exact = f64::from(channel) / 255.0;
            assert!((f64::from(value) - exact).abs() <= f64::from(f32::EPSILON) / 2.0);
            assert_eq!((value * 255.0).round() as u8, channel);
        }
        assert!(capture.png.get().is_none(), "raw reads never encode PNG");
    }

    #[test]
    fn capture_raster_resources_share_immutable_pixels_without_a_codec_roundtrip() {
        let capture = presentation_fixture();
        assert!(capture.image.get().is_none());
        let first = capture.raster_resource().unwrap();
        let second = capture.raster_resource().unwrap();
        let first_pixels = first.shared_pixels();
        let second_pixels = second.shared_pixels();
        assert!(Arc::ptr_eq(&first_pixels, &second_pixels));
        assert_eq!(first_pixels.as_ref(), capture.rgba.as_bytes());
        assert!(
            capture.png.get().is_none(),
            "image ingestion never encodes PNG"
        );
        let expected = capture.rgba.as_bytes().to_vec();
        drop(capture);
        assert_eq!(first_pixels.as_ref(), expected);
        assert_eq!(second_pixels.as_ref(), expected);
    }

    #[test]
    fn rooted_scene_readback_keeps_sampled_camera_and_light_pixels_after_owner_drop() {
        use fmn_mobject::{
            ImageColorSpace, ImageResource, ImageSampler, Placement, RecordBuffer, RecordSchema,
            RenderPrimitive, uniforms::Uniforms,
        };

        fn assert_send_sync_copy<T: Send + Sync + Copy>() {}
        assert_send_sync_copy::<ReadbackDependencies>();
        let _lock = crate::python_embedding_lock();
        let mut source = Stage::new();
        let schema = RecordSchema::new(
            &[("point", 3), ("d_normal_point", 3), ("rgba", 4)],
            &["point"],
            &["point", "d_normal_point"],
        )
        .unwrap();
        let mut records = RecordBuffer::new(schema, 4).unwrap();
        for (index, point) in [
            [-2.0, -1.5, 0.0],
            [-2.0, 1.5, 0.0],
            [2.0, -1.5, 0.0],
            [2.0, 1.5, 0.0],
        ]
        .iter()
        .enumerate()
        {
            assert!(records.write(index, "point", point));
            assert!(records.write(index, "d_normal_point", &[point[0], point[1], 1.0]));
            assert!(records.write(index, "rgba", &[0.8, 0.25, 0.1, 1.0]));
        }
        let surface = source.add(
            Mobject::from_buffer(records)
                .with_render_primitive(RenderPrimitive::SurfaceGrid { resolution: (2, 2) })
                .with_uniforms(Uniforms {
                    shading: [0.3, 0.2, 0.4],
                    depth_test: true,
                    ..Uniforms::default()
                }),
        );
        source.add_to_scene(surface).unwrap();
        let mut camera = Camera::new(fmn_render::CameraConfig {
            resolution: (96, 64),
            light_source_position: [0.0, 0.0, -4.0],
            ..fmn_render::CameraConfig::default()
        })
        .unwrap();
        camera
            .frame_mut()
            .set_euler_angles(Some(0.15), Some(0.35), None)
            .unwrap();
        let previous_points = PyCameraFrameCore::canonical_points(camera.frame());
        let frame = source.add(Mobject::from_points(&previous_points));
        source
            .set_placement(frame, Placement::from_translation([0.75, -0.5, 0.0]))
            .unwrap();
        let light = source.add(Mobject::new());
        let light_point = source.add(Mobject::from_points(&[[2.0, -3.0, 4.0]]));
        source.attach(light, light_point).unwrap();
        source
            .set_placement(light_point, Placement::from_translation([1.0, 0.0, 0.5]))
            .unwrap();
        let render_light = source.add(Mobject::from_points(&[[6.0, 3.0, 8.0]]));
        let image = ImageResource::rgba8(
            1,
            1,
            vec![10, 20, 30, 255],
            ImageColorSpace::Srgb,
            ImageSampler::default(),
        )
        .unwrap();
        let hidden_pixels = image.shared_pixels();
        let hidden_image = source.add(Mobject::new().with_image_resource(image));
        for _ in 0..512 {
            let old = source.add(Mobject::from_points(&[[8.0, 9.0, 10.0]; 32]));
            source.add_to_scene(old).unwrap();
            source.remove_from_scene(old);
        }
        let callbacks = Rc::new(std::cell::Cell::new(0));
        let callback_calls = Rc::clone(&callbacks);
        source
            .add_dt_updater(
                surface,
                move |_, _, _| callback_calls.set(callback_calls.get() + 1),
                false,
            )
            .unwrap();
        let views = [surface, frame, light_point]
            .map(|mob| source.get_mut(mob).unwrap().buffer.export_view(true));
        let slot = Rc::new(RefCell::new(None));
        let mut readback = SceneReadback {
            target: Some(SceneCapture {
                slot: Rc::clone(&slot),
                camera: camera.clone(),
                frame_points: Some((frame, previous_points)),
                light_mob: Some(light),
                threads: 1,
            }),
        };
        let empty = SceneReadback::default();
        assert!(empty.dependencies().is_none());
        empty.capture_stage(&source);
        let dependencies = readback.dependencies().expect("bound native camera");
        let mut captures = Vec::new();
        for threads in [1, 4, 16] {
            readback.target.as_mut().unwrap().threads = threads;
            readback.capture_stage(&source);
            let pending = slot.borrow_mut().take().unwrap();
            assert_eq!(pending.state.retained_object_count(), 4);
            captures.push(pending);
        }
        readback.capture_state(dependencies.freeze_stage(&source));
        captures.push(slot.borrow_mut().take().unwrap());
        let shared = dependencies.freeze_stage_with_render_light(&source, Some(render_light));
        assert_eq!(shared.retained_object_count(), 5);
        assert!(shared.clone().materialize().contains(render_light));
        readback.capture_state(shared);
        captures.push(slot.borrow_mut().take().unwrap());
        assert_eq!(Rc::strong_count(&callbacks), 2);
        assert_eq!(
            Arc::strong_count(&hidden_pixels),
            2,
            "owner readback must never create a whole-arena snapshot cache"
        );

        let full = PendingCapture {
            state: source.freeze_render_state(),
            camera: camera.clone(),
            frame_points: Some((frame, previous_points)),
            light_mob: Some(light),
            threads: 1,
        };
        let expected = full.render().unwrap().rgba.as_bytes().to_vec();
        drop(full);
        assert_ne!(
            expected,
            CameraCapture::render_stage(&source, &camera, 1)
                .unwrap()
                .rgba
                .as_bytes(),
            "the sampled camera/light controls must affect actual surface pixels"
        );
        let clock = fmn_anim::RationalFrameClock::new(4).unwrap();
        let rng = fmn_core::rng::RngRoot::from_seed(19);
        for shared in [false, true] {
            let packet = FramePacket::freeze_barrier(&source, &clock, &rng);
            let journal = shared.then(|| packet.clone());
            readback.capture(packet);
            let pending = slot.borrow_mut().take().unwrap();
            assert_eq!(pending.state.retained_object_count(), 4);
            captures.push(pending);
            if let Some(journal) = journal {
                let replay = journal.materialize_stage();
                assert!(replay.contains(hidden_image));
                assert_eq!(replay.updater_ids(surface).len(), 1);
            }
        }
        assert!(views[0].write(0, "point", &[50.0, 50.0, 0.0]));
        assert!(views[1].write(0, "point", &[4.0, 2.0, 0.0]));
        assert!(views[2].write(0, "point", &[0.0, 0.0, -4.0]));
        source.shift(render_light, [50.0, 0.0, 0.0]);
        let changed = PendingCapture {
            state: source.freeze_render_state(),
            camera,
            frame_points: Some((frame, previous_points)),
            light_mob: Some(light),
            threads: 1,
        };
        assert_ne!(expected, changed.render().unwrap().rgba.as_bytes());
        drop(changed);
        drop(source);
        assert_eq!(Arc::strong_count(&hidden_pixels), 1);
        assert_eq!(Rc::strong_count(&callbacks), 1);
        assert_eq!(callbacks.get(), 0);
        for capture in captures {
            let stage = capture.state.clone().materialize();
            assert_eq!(stage.roots(), &[surface]);
            assert_eq!(stage.family(light), [light, light_point]);
            if stage.contains(render_light) {
                assert_eq!(stage.get_center(render_light), [6.0, 3.0, 8.0]);
            }
            assert!(stage.updater_ids(surface).is_empty());
            assert!(!stage.contains(hidden_image));
            let pixels =
                std::thread::spawn(move || capture.render().unwrap().rgba.as_bytes().to_vec())
                    .join()
                    .unwrap();
            assert_eq!(pixels, expected);
        }
    }

    #[test]
    fn rooted_scene_readback_preserves_stale_camera_and_light_refusals() {
        let _lock = crate::python_embedding_lock();
        Python::initialize();
        Python::attach(|py| {
            let mut source = Stage::new();
            let visible = source.add(Mobject::new());
            source.add_to_scene(visible).unwrap();
            let deleted = source.add(Mobject::from_points(&[[1.0, 2.0, 3.0]; 5]));
            source.delete(deleted).unwrap();
            let replacement = source.add(Mobject::new());
            let foreign = Stage::new().add(Mobject::new());
            let camera = Camera::new(fmn_render::CameraConfig {
                resolution: (16, 16),
                ..fmn_render::CameraConfig::default()
            })
            .unwrap();
            for invalid in [deleted, foreign] {
                for is_frame in [false, true] {
                    let slot = Rc::new(RefCell::new(None));
                    let readback = SceneReadback {
                        target: Some(SceneCapture {
                            slot: Rc::clone(&slot),
                            camera: camera.clone(),
                            frame_points: is_frame.then_some((invalid, [[0.0; 3]; 5])),
                            light_mob: (!is_frame).then_some(invalid),
                            threads: 1,
                        }),
                    };
                    for packet in [false, true] {
                        if packet {
                            readback.capture(FramePacket::freeze_barrier(
                                &source,
                                &fmn_anim::RationalFrameClock::new(4).unwrap(),
                                &fmn_core::rng::RngRoot::from_seed(19),
                            ));
                        } else {
                            readback.capture_stage(&source);
                        }
                        let pending = slot.borrow().clone().unwrap();
                        assert_eq!(pending.state.retained_object_count(), 1);
                        let state = pending.state.clone().materialize();
                        assert!(!state.contains(invalid));
                        assert!(!state.contains(replacement));
                        let error = take_scene_capture(py, &slot)
                            .err()
                            .expect("invalid camera dependency must refuse readback");
                        assert!(error.is_instance_of::<StaleHandleError>(py));
                        assert!(Arc::ptr_eq(slot.borrow().as_ref().unwrap(), &pending));
                    }
                }
            }
        });
    }

    #[test]
    fn production_style_writes_retain_geometry_and_preserve_python_semantics() {
        let report = super::run_portal_gauntlet_style_retention()
            .expect("style writes retain native outlines and public NumPy semantics");
        assert_eq!(report.style_cases, 12);
        assert_eq!(report.reused_outlines, 36);
        assert_eq!(report.rendered_frames, 18);
        assert_eq!(report.point_invalidations, 2);
    }

    #[test]
    fn production_rectangle_recovery_preserves_views_snapshots_and_pixels() {
        let (rectangles, frames, _) = super::run_portal_gauntlet_rectangle_recovery()
            .expect("portal rectangle recovery through native retained rendering");
        assert_eq!((rectangles, frames), (61, 13));
    }

    #[test]
    fn production_disc_recovery_preserves_views_snapshots_and_pixels() {
        let (discs, frames, _) = super::run_portal_gauntlet_disc_recovery()
            .expect("portal disc recovery through native retained rendering");
        assert_eq!((discs, frames), (61, 13));
    }

    #[test]
    fn production_rounded_rectangle_recovery_preserves_views_snapshots_and_pixels() {
        let (rounded_rectangles, frames, _) =
            super::run_portal_gauntlet_rounded_rectangle_recovery()
                .expect("portal quadratic rounded rectangle recovery through retained rendering");
        assert_eq!((rounded_rectangles, frames), (61, 13));
    }

    #[test]
    fn production_camera_frame_points_acceptance_suite() {
        let cases = super::run_portal_gauntlet_camera_frame_points()
            .expect("camera point views, groups, copies, animation and rendered capture agree");
        assert!(cases >= 26, "camera lifecycle cases did not all run");
    }

    #[test]
    fn production_scene_state_acceptance_suite() {
        crate::with_python_test_module("scene state", |py, _module, globals| {
            let source = std::ffi::CString::new(include_str!("../tests/scene_state.py"))
                .expect("scene state suite contains no NUL");
            py.run(source.as_c_str(), Some(globals), Some(globals))
                .inspect_err(|error| error.print(py))
                .expect("native scene snapshots preserve family identities, camera and pixels");
        });
    }

    #[test]
    fn production_terminal_preview_acceptance_suite() {
        crate::with_python_test_module("terminal preview", |py, _module, globals| {
            let source =
                std::ffi::CString::new(include_str!("../tests/terminal_preview.py")).unwrap();
            py.run(source.as_c_str(), Some(globals), Some(globals))
                .inspect_err(|error| error.print(py))
                .expect("native terminal snapshots preserve pixels and scene state");
        });
    }

    #[test]
    fn production_rich_preview_acceptance_suite() {
        crate::with_python_test_module("rich preview", |py, _module, globals| {
            let source =
                std::ffi::CString::new(include_str!("../tests/camera_snapshot.py")).unwrap();
            py.run(source.as_c_str(), Some(globals), Some(globals))
                .inspect_err(|error| error.print(py))
                .expect("native PNG snapshots and observational console preview");
        });
    }

    #[test]
    fn production_camera_readback_acceptance_suite() {
        let cases = super::run_portal_gauntlet_scene_readback()
            .expect("native camera readback preserves scene state and pixels");
        assert_eq!(
            cases, 22,
            "native updater and snapshot reuse cases must run"
        );
    }

    /// fm-5wq.46: the semantic witness through the portal's scene render and
    /// camera readback reads right side up, and a planted vertical mirror of
    /// each frame fails the orientation oracles.
    #[test]
    fn portal_routes_pass_the_semantic_sanity_oracles() {
        use pyo3::types::{PyAnyMethods, PyDictMethods};
        crate::with_python_test_module("semantic witness", |py, _module, globals| {
            let source =
                std::ffi::CString::new(include_str!("../tests/semantic_witness.py")).unwrap();
            py.run(source.as_c_str(), Some(globals), Some(globals))
                .inspect_err(|error| error.print(py))
                .expect("portal frames satisfy the semantic sanity oracles");
            let routes: u64 = globals
                .get_item("semantic_witness_report")
                .unwrap()
                .expect("the suite reports its routes")
                .get_item("routes")
                .unwrap()
                .extract()
                .unwrap();
            assert_eq!(routes, 2);
        });
    }
}
