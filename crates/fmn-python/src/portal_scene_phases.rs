//! Public Scene lifecycle hooks with one native animation/clock/output owner.
//!
//! This is the same released Choreo driver as ordinary portal playback. Only
//! its three phase boundaries are exposed to cooperative Python Scene hooks;
//! no frame is resampled, replayed, or advanced through a second scheduler.

use super::*;

pub(super) fn requested(scene: &Bound<'_, PyScene>) -> PyResult<Option<Py<PyAny>>> {
    Ok(scene
        .getattr("__dict__")?
        .cast::<PyDict>()?
        .get_item("_fmn_scene_phase_dispatch")?
        .map(Bound::unbind))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Ready,
    Beginning,
    Begun,
    Progressing,
    Progressed,
    Finishing,
    Finished,
    Aborted,
}

#[pyclass(unsendable)]
struct ScenePlayPhases {
    scene: Option<Py<PyScene>>,
    engine: Engine,
    animations: Option<Vec<Box<dyn fmn_anim::Animation>>>,
    overrides: Option<fmn_scene::PlayOverrides>,
    callbacks: Vec<Option<Py<PyAny>>>,
    sink: Option<PortalSceneSink>,
    setup: Option<fmn_scene::PreparingPlay>,
    play: Option<fmn_scene::SteppedPlay>,
    wait: Option<fmn_scene::SteppedWait>,
    run_time: f64,
    run_time_frames: Option<u64>,
    phase: Phase,
}

impl ScenePlayPhases {
    fn enter(&mut self, expected: Phase, active: Phase, name: &str) -> PyResult<()> {
        if self.phase != expected {
            return Err(PyRuntimeError::new_err(format!(
                "Scene animation phase {name} is recursive, repeated, or out of order"
            )));
        }
        self.phase = active;
        Ok(())
    }

    fn abort(&mut self) {
        if let Some(sink) = self.sink.as_mut() {
            if let Some(setup) = self.setup.take() {
                self.engine
                    .borrow_mut()
                    .abort_stepped_play_setup(setup, sink);
            }
            if let Some(play) = self.play.take() {
                self.engine.borrow_mut().abort_stepped_play(play, sink);
            }
            if let Some(wait) = self.wait.take() {
                self.engine.borrow_mut().abort_stepped_wait(wait, sink);
            }
        }
        self.phase = Phase::Aborted;
    }

    fn release(&mut self) {
        self.scene = None;
        self.animations = None;
        self.overrides = None;
        self.callbacks.clear();
    }
}

#[pymethods]
impl ScenePlayPhases {
    fn begin(&mut self, py: Python<'_>) -> PyResult<()> {
        self.enter(Phase::Ready, Phase::Beginning, "begin")?;
        let scene = self.scene.as_ref().expect("live phase owner").clone_ref(py);
        let scene = scene.bind(py);
        let engine = Rc::clone(&self.engine);
        let sink = self.sink.as_mut().expect("live phase sink");
        let animations = self.animations.take().expect("unbegun animations");
        let overrides = self.overrides.take().expect("unbegun overrides");
        if animations.is_empty() {
            if sink.camera.is_some() {
                let public_initial = if portal_playback::requires_public_scene_update(scene)? {
                    portal_playback::run_scene_update_phase(scene, 0.0)?.1
                } else {
                    false
                };
                self.wait = Some(
                    {
                        let mut runtime = engine.borrow_mut();
                        if let Some(frames) = self.run_time_frames {
                            if public_initial {
                                runtime.begin_stepped_wait_frames_after_updaters(frames, sink)
                            } else {
                                runtime.begin_stepped_wait_frames(frames, sink)
                            }
                        } else if public_initial {
                            runtime.begin_stepped_wait_after_updaters(Some(self.run_time), sink)
                        } else {
                            runtime.begin_stepped_wait(Some(self.run_time), sink)
                        }
                    }
                    .map_err(scene_error)?,
                );
            }
        } else {
            self.setup = engine
                .borrow_mut()
                .prepare_stepped_play(animations, overrides, sink)
                .map_err(play_error)?;
            let setup = self
                .setup
                .as_mut()
                .ok_or_else(|| PyRuntimeError::new_err("a nonempty play did not prepare"))?;
            loop {
                let index = engine
                    .borrow_mut()
                    .begin_stepped_play_animation(setup)
                    .map_err(play_error)?;
                let Some(index) = index else {
                    break;
                };
                if let Some(callback) = &self.callbacks[index] {
                    crossing::record(CrossingClass::MethodDispatch);
                    callback.bind(py).call_method0("begin")?;
                }
                engine
                    .borrow_mut()
                    .complete_stepped_play_begin(setup)
                    .map_err(play_error)?;
            }
            self.play = Some(
                engine
                    .borrow_mut()
                    .complete_stepped_play_setup(self.setup.take().expect("prepared play"))
                    .map_err(play_error)?,
            );
        }
        self.phase = Phase::Begun;
        Ok(())
    }

    fn progress(&mut self, py: Python<'_>) -> PyResult<()> {
        self.enter(Phase::Begun, Phase::Progressing, "progress")?;
        let scene = self.scene.as_ref().expect("live phase owner").clone_ref(py);
        let scene = scene.bind(py);
        let engine = Rc::clone(&self.engine);
        let sink = self.sink.as_mut().expect("live phase sink");
        if let Some(play) = self.play.as_mut() {
            let has_callbacks = self.callbacks.iter().any(Option::is_some);
            loop {
                if has_callbacks {
                    loop {
                        let animation = engine
                            .borrow_mut()
                            .prepare_stepped_play_animation(play)
                            .map_err(play_error)?;
                        let Some(animation) = animation else {
                            break;
                        };
                        if let Some(callback) = &self.callbacks[animation.animation_index] {
                            crossing::record(CrossingClass::MethodDispatch);
                            portal_playback::run_animation_frame_phase(
                                scene,
                                callback.bind(py),
                                &animation,
                            )?;
                        }
                    }
                }
                let release = engine
                    .borrow_mut()
                    .prepare_stepped_play_frame(play)
                    .map_err(play_error)?;
                let Some(release) = release else {
                    break;
                };
                sink.apply_camera_before_updaters(py, release.time)?;
                let (python_ns, native_updater_ns, completed) =
                    portal_playback::run_scene_capture_frame_update_phase(
                        scene,
                        release.dt,
                        release.time.fps(),
                    )?;
                if completed {
                    play.mark_scene_updaters_complete().map_err(play_error)?;
                }
                synchronize_portal_camera(scene)?;
                let native_start = Instant::now();
                engine
                    .borrow_mut()
                    .complete_stepped_play_frame(play, sink)
                    .map_err(play_error)?;
                let native_ns = u64::try_from(native_start.elapsed().as_nanos())
                    .unwrap_or(u64::MAX)
                    .saturating_add(native_updater_ns);
                crossing::record_phase(python_ns, native_ns);
            }
        } else if let Some(wait) = self.wait.as_mut() {
            loop {
                let release = engine
                    .borrow_mut()
                    .prepare_stepped_wait_frame(wait)
                    .map_err(scene_error)?;
                let Some(release) = release else {
                    break;
                };
                sink.apply_camera_before_updaters(py, release.time)?;
                let (python_ns, native_updater_ns, completed) =
                    portal_playback::run_scene_capture_frame_update_phase(
                        scene,
                        release.dt,
                        release.time.fps(),
                    )?;
                if completed {
                    wait.mark_scene_updaters_complete().map_err(scene_error)?;
                }
                synchronize_portal_camera(scene)?;
                let native_start = Instant::now();
                engine
                    .borrow_mut()
                    .complete_stepped_wait_frame(wait, sink)
                    .map_err(scene_error)?;
                let native_ns = u64::try_from(native_start.elapsed().as_nanos())
                    .unwrap_or(u64::MAX)
                    .saturating_add(native_updater_ns);
                crossing::record_phase(python_ns, native_ns);
            }
        }
        self.phase = Phase::Progressed;
        Ok(())
    }

    fn finish(&mut self, py: Python<'_>) -> PyResult<()> {
        self.enter(Phase::Progressed, Phase::Finishing, "finish")?;
        let scene = self.scene.as_ref().expect("live phase owner").clone_ref(py);
        let scene = scene.bind(py);
        let engine = Rc::clone(&self.engine);
        let sink = self.sink.as_mut().expect("live phase sink");
        if let Some(play) = self.play.as_mut() {
            if self.callbacks.iter().any(Option::is_some) {
                loop {
                    let finished = engine
                        .borrow_mut()
                        .finish_stepped_play_animation(play)
                        .map_err(play_error)?;
                    let Some((index, resumed)) = finished else {
                        break;
                    };
                    run_resumed_python_updaters(scene, &resumed)?;
                    if let Some(callback) = &self.callbacks[index] {
                        crossing::record(CrossingClass::MethodDispatch);
                        callback.bind(py).call_method0("finish")?;
                        if callback.bind(py).hasattr("clean_up_from_scene")? {
                            callback
                                .bind(py)
                                .call_method1("clean_up_from_scene", (scene,))?;
                        }
                    }
                    engine
                        .borrow_mut()
                        .complete_stepped_play_finish(play)
                        .map_err(play_error)?;
                }
            }
            sink.finish_camera_before_updaters(py)?;
            let resumed = engine
                .borrow_mut()
                .finish_stepped_play_animations(play)
                .map_err(play_error)?;
            run_resumed_python_updaters(scene, &resumed)?;
            if portal_playback::run_scene_update_phase(scene, 0.0)?.1 {
                play.mark_final_scene_updaters_complete()
                    .map_err(play_error)?;
            }
            synchronize_portal_camera(scene)?;
            engine
                .borrow_mut()
                .finish_stepped_play(self.play.take().expect("finished play"), sink)
                .map_err(play_error)?;
        } else if self.wait.is_some() {
            sink.finish_camera_before_updaters(py)?;
            let (_, completed) = portal_playback::run_scene_update_phase(scene, 0.0)?;
            synchronize_portal_camera(scene)?;
            if !completed {
                engine.borrow_mut().stage_mut().update(0.0);
            }
            engine
                .borrow_mut()
                .finish_stepped_wait(self.wait.take().expect("finished wait"), sink)
                .map_err(scene_error)?;
        }
        self.phase = Phase::Finished;
        Ok(())
    }
}

fn play_error(error: fmn_scene::SceneError) -> PyErr {
    let text = error.to_string();
    if text.contains("become between records of different schemas") {
        PyRuntimeError::new_err(format!(
            "{text}; revealing a sampled Surface awaits the engine's \
             surface partial-reveal mechanism (Surface.pointwise_become_partial)"
        ))
    } else {
        scene_error(error)
    }
}

pub(super) fn drive(
    scene: &Bound<'_, PyScene>,
    dispatch: Py<PyAny>,
    animations: Vec<Box<dyn fmn_anim::Animation>>,
    overrides: fmn_scene::PlayOverrides,
    callbacks: Vec<Option<Py<PyAny>>>,
    mut sink: PortalSceneSink,
    duration: (f64, Option<u64>),
) -> PyResult<PortalSceneSink> {
    let (run_time, run_time_frames) = duration;
    sink.pure_play = false;
    sink.readback_every_frame = true;
    let py = scene.py();
    let controller = Py::new(
        py,
        ScenePlayPhases {
            scene: Some(scene.clone().unbind()),
            engine: Rc::clone(&scene.borrow().engine),
            animations: Some(animations),
            overrides: Some(overrides),
            callbacks,
            sink: Some(sink),
            setup: None,
            play: None,
            wait: None,
            run_time,
            run_time_frames,
            phase: Phase::Ready,
        },
    )?;
    let result = dispatch.bind(py).call1((&controller,));
    let mut owner = controller.borrow_mut(py);
    let result = result.and_then(|_| {
        if owner.phase == Phase::Finished {
            Ok(())
        } else {
            Err(PyRuntimeError::new_err(
                "Scene animation phases did not finish",
            ))
        }
    });
    if result.is_err() {
        owner.abort();
    }
    owner.release();
    result?;
    Ok(owner.sink.take().expect("completed phase sink"))
}
