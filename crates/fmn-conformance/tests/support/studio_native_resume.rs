//! Registered updater restoration and journal suffixes under a prefix-sized budget.

use fmn_anim::{Animation, FrameMetadata, FramePacket};
use fmn_core::color::LinearRgba;
use fmn_library::VStyle;
use fmn_mobject::{Mob, Stage};
use fmn_render::{
    EngineIdentity, FrameConfig, RetainedFrameRendererConfig, ScreenMap, Tiling, Viewport,
};
use fmn_scene::{
    CaptureReason, IntegrationError, Journal, LifecycleEvent, NullSceneSink, RuntimeConfig, Scene,
    SceneSink,
};
use fmn_studio::native::{
    NativeReplayPolicy, NativeRestoreMode, NativeSceneProgram, NativeSceneWorker, NativeSegment,
    NativeUpdaterRegistry, NativeWorkerConfig,
};
use fmn_studio::protocol::studio_seek_command;
use fmn_studio::{
    Checkpoint, FramePayload, JournalReplay, ServiceError, SupervisorRequest, WorkerErrorCode,
    WorkerResponse, WorkerService, protocol_digest,
};

use super::{LogEvent, RunCtx, RunOutcome, ScenarioError, fail};

const NAME: &str = "NativeRegisteredCheckpoint";

fn service_error(error: impl std::fmt::Display) -> ServiceError {
    ServiceError::new(WorkerErrorCode::ExecutionFailed, error.to_string())
}

fn drift(stage: &mut Stage, mob: Mob, dt: f64) {
    // Zero-dt prologues are observable, so crossing an empty wait must still
    // run its original lifecycle once after restoration.
    stage.shift(mob, [dt * 0.05 + 0.0002, 0.0, 0.0]);
}

fn program() -> Result<NativeSceneProgram, ServiceError> {
    let mut scene = Scene::new(RuntimeConfig::default(), 71).map_err(service_error)?;
    let root = scene
        .add_mobject(fmn_library::Circle::new().radius(0.4).build())
        .map_err(service_error)?;
    let mut registry = NativeUpdaterRegistry::new();
    registry.register_dt(
        scene.stage_mut(),
        root,
        protocol_digest(b"e2e-registered-drift-v1"),
        drift,
    )?;
    NativeSceneProgram::new(
        scene,
        vec![
            NativeSegment::WaitFrames { frames: 0 },
            NativeSegment::WaitFrames { frames: 602 },
            NativeSegment::WaitFrames { frames: 0 },
            NativeSegment::WaitFrames { frames: 298 },
        ],
        900,
    )?
    .with_checkpoint_registry(registry)
}

fn config() -> NativeWorkerConfig {
    let renderer = RetainedFrameRendererConfig {
        frame: FrameConfig::new(
            Viewport {
                width: 96,
                height: 64,
            },
            ScreenMap {
                scale: 20.0,
                origin: [32.0, 32.0],
                y_up: true,
            },
            LinearRgba {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            },
        ),
        tiling: Tiling {
            macro_tile: 64,
            fine_tile: 8,
        },
        engine: EngineIdentity::certified(),
        threads: 1,
    };
    let mut config = NativeWorkerConfig::new(
        NAME,
        protocol_digest(b"native-registered-checkpoint-e2e-build"),
        protocol_digest(include_bytes!("studio_native_resume.rs")),
        901,
        30,
        renderer,
    );
    config.replay = NativeReplayPolicy::Checkpointed;
    config
}

fn commit(
    worker: &mut NativeSceneWorker,
    frame: i64,
    journal: &mut Journal,
) -> Result<(), ScenarioError> {
    let WorkerResponse::JournalSegment {
        start_entry,
        journal: bytes,
        ..
    } = worker
        .handle(SupervisorRequest::Play {
            scene: NAME.into(),
            command: studio_seek_command(NAME, frame).map_err(|e| fail(e.to_string()))?,
        })
        .map_err(|e| fail(e.to_string()))?
    else {
        return Err(fail("registered native seek omitted its journal receipt"));
    };
    let segment = Journal::from_bytes(&bytes).map_err(|e| fail(e.to_string()))?;
    if start_entry != journal.entries().len() as u64 || segment.entries().len() != 1 {
        return Err(fail("registered native journal position changed"));
    }
    journal
        .record(
            segment.entries()[0]
                .try_clone()
                .map_err(|e| fail(e.to_string()))?,
        )
        .map_err(|e| fail(e.to_string()))?;
    Ok(())
}

fn restore(worker: &mut NativeSceneWorker, checkpoint: Checkpoint) -> Result<(), ScenarioError> {
    worker
        .handle(SupervisorRequest::RestoreCheckpoint(checkpoint))
        .map_err(|e| fail(e.to_string()))?;
    let report = worker
        .last_restore()
        .ok_or_else(|| fail("restore receipt is absent"))?;
    if report.mode != NativeRestoreMode::Checkpoint
        || report.frame != 600
        || report.fallback.is_some()
    {
        return Err(fail(
            "registered native checkpoint unexpectedly replayed its prefix",
        ));
    }
    Ok(())
}

fn png(worker: &mut NativeSceneWorker, frame: i64) -> Result<Vec<u8>, ScenarioError> {
    let requested = u64::try_from(frame).map_err(|error| fail(error.to_string()))?;
    let WorkerResponse::Frame(capture) = worker
        .handle(SupervisorRequest::Scrub {
            scene: NAME.into(),
            frame,
        })
        .map_err(|e| fail(e.to_string()))?
    else {
        return Err(fail("registered native continuation omitted its PNG"));
    };
    if capture.frame_index != requested {
        return Err(fail("native continuation returned a different frame"));
    }
    match capture.payload {
        FramePayload::Pipe { bytes, .. } => Ok(bytes),
        _ => Err(fail(
            "registered native continuation used an unexpected payload",
        )),
    }
}

#[derive(Default)]
struct PureWaitSink {
    captures: u64,
    last: Option<FrameMetadata>,
    events: Vec<LifecycleEvent>,
}

impl SceneSink for PureWaitSink {
    fn event(&mut self, event: LifecycleEvent) -> Result<(), IntegrationError> {
        self.events.push(event);
        Ok(())
    }

    fn capture_state_required(&self) -> bool {
        false
    }

    fn capture(
        &mut self,
        reason: CaptureReason,
        packet: FramePacket,
    ) -> Result<(), IntegrationError> {
        self.capture_metadata(reason, packet.metadata())
    }

    fn capture_metadata(
        &mut self,
        _reason: CaptureReason,
        metadata: FrameMetadata,
    ) -> Result<(), IntegrationError> {
        self.captures += 1;
        self.last = Some(metadata);
        Ok(())
    }
}

fn pure_wait_scene() -> Result<Scene, ScenarioError> {
    let mut scene = Scene::new(
        RuntimeConfig {
            fps: 24,
            ..RuntimeConfig::default()
        },
        71,
    )
    .map_err(|e| fail(e.to_string()))?;
    scene
        .add_mobject(fmn_library::Circle::new().radius(0.4).build())
        .map_err(|e| fail(e.to_string()))?;
    Ok(scene)
}

fn pure_wait_resume() -> Result<u64, ScenarioError> {
    const FRAMES: u64 = 4096;
    const PREFIX: u64 = 7;
    let mut source = pure_wait_scene()?;
    source
        .wait_frames(3, &mut NullSceneSink)
        .map_err(|e| fail(e.to_string()))?;
    let mut original = source
        .begin_seekable_wait_frames(FRAMES, &mut NullSceneSink)
        .map_err(|e| fail(e.to_string()))?;
    for _ in 0..PREFIX {
        source
            .prepare_stepped_wait_frame(&mut original)
            .map_err(|e| fail(e.to_string()))?;
        source
            .complete_stepped_wait_frame(&mut original, &mut NullSceneSink)
            .map_err(|e| fail(e.to_string()))?;
    }
    let cursor = source
        .checkpoint_stepped_wait(&original)
        .map_err(|e| fail(e.to_string()))?;
    let bytes = source.state_bytes().map_err(|e| fail(e.to_string()))?;
    let mut resumed = pure_wait_scene()?;
    // This exercises the public low-level lifecycle contract. Native workers
    // separately refuse opaque preflight captures for checkpoint admission.
    let preflight_calls = std::rc::Rc::new(std::cell::Cell::new(0_u64));
    let observed = std::rc::Rc::clone(&preflight_calls);
    resumed
        .set_preflight_hook(move |_, _| {
            observed.set(observed.get() + 1);
            Ok(())
        })
        .map_err(|e| fail(e.to_string()))?;
    resumed
        .restore_state_bytes(&bytes)
        .map_err(|e| fail(e.to_string()))?;
    let mut wait = resumed
        .resume_stepped_wait(cursor)
        .map_err(|e| fail(e.to_string()))?;
    if resumed.state_bytes().map_err(|e| fail(e.to_string()))? != bytes {
        return Err(fail("pure wait admission replayed part of the prefix"));
    }
    let sample = resumed
        .try_advance_pure_wait(&mut wait, FRAMES - PREFIX)
        .map_err(|e| fail(e.to_string()))?
        .ok_or_else(|| fail("restored pure wait lost its unobserved advance proof"))?;
    if sample.frame_index() != 4099
        || sample.segment_frame() != 4096
        || sample.alpha().to_bits() != 1.0_f64.to_bits()
        || !wait.frames_complete()
        || resumed.play_count() != 1
        || preflight_calls.get() != 0
    {
        return Err(fail(
            "pure continuation changed its sample, callback history or pending epilogue",
        ));
    }

    // Independent oracle: ordinary serial Scene stepping, retaining only the
    // latest capture metadata so the fast scenario needs no frame archive.
    let mut control = pure_wait_scene()?;
    control
        .wait_frames(3, &mut NullSceneSink)
        .map_err(|e| fail(e.to_string()))?;
    let mut control_wait = control
        .begin_stepped_wait_frames(FRAMES, &mut NullSceneSink)
        .map_err(|e| fail(e.to_string()))?;
    let mut samples = PureWaitSink::default();
    for _ in 0..FRAMES {
        control
            .prepare_stepped_wait_frame(&mut control_wait)
            .map_err(|e| fail(e.to_string()))?;
        control
            .complete_stepped_wait_frame(&mut control_wait, &mut samples)
            .map_err(|e| fail(e.to_string()))?;
    }
    let expected = samples
        .last
        .ok_or_else(|| fail("serial pure wait omitted its last capture"))?;
    if samples.captures != FRAMES
        || sample != expected
        || sample.rng_fork("pure-resume").state() != expected.rng_fork("pure-resume").state()
        || resumed.state_bytes().map_err(|e| fail(e.to_string()))?
            != control.state_bytes().map_err(|e| fail(e.to_string()))?
    {
        return Err(fail(
            "one restored pure jump diverged from ordinary serial samples",
        ));
    }
    let mut finish = PureWaitSink::default();
    let mut control_finish = PureWaitSink::default();
    let report = resumed
        .finish_stepped_wait(wait, &mut finish)
        .map_err(|e| fail(e.to_string()))?;
    let expected_report = control
        .finish_stepped_wait(control_wait, &mut control_finish)
        .map_err(|e| fail(e.to_string()))?;
    if report.begin_state.is_some()
        || report.base_frame != 3
        || report.n_frames != 4096
        || report.purity != expected_report.purity
        || finish.events != control_finish.events
        || finish.captures != 0
        || resumed.play_count() != 2
    {
        return Err(fail(
            "pure continuation lost its original finish or fabricated a begin snapshot",
        ));
    }
    resumed
        .wait_frames(0, &mut NullSceneSink)
        .map_err(|e| fail(e.to_string()))?;
    control
        .wait_frames(0, &mut NullSceneSink)
        .map_err(|e| fail(e.to_string()))?;
    if preflight_calls.get() != 0
        || resumed.state_bytes().map_err(|e| fail(e.to_string()))?
            != control.state_bytes().map_err(|e| fail(e.to_string()))?
    {
        return Err(fail(
            "pure continuation replayed preflight on the following segment",
        ));
    }
    Ok(FRAMES - PREFIX)
}

pub(super) fn run(ctx: &mut RunCtx) -> Result<RunOutcome, ScenarioError> {
    let pure_suffix_frames = pure_wait_resume()?;
    let mut serial = program().map_err(|e| fail(e.to_string()))?;
    for _ in 0..600 {
        if serial
            .next_frame()
            .map_err(|e| fail(e.to_string()))?
            .is_none()
        {
            return Err(fail("serial registered updater ended before checkpoint"));
        }
    }
    let mut source = NativeSceneWorker::new(config(), program).map_err(|e| fail(e.to_string()))?;
    let mut journal = Journal::new();
    commit(&mut source, 600, &mut journal)?;
    let entry = &journal.entries()[0];
    let state = entry
        .checkpoint
        .clone()
        .ok_or_else(|| fail("checkpoint is absent"))?;
    if !state.starts_with(b"FMNR") {
        return Err(fail("registered wait did not produce a resumable envelope"));
    }
    let checkpoint = Checkpoint {
        scene: NAME.into(),
        after_entry: 0,
        state_hash: entry.state_hash,
        state: state.clone(),
    };
    let mut recovery_config = config();
    // Cold reconstruction of frame600 is impossible under this budget.
    // The frame601..608 suffix must be the only evaluated historical work.
    recovery_config.max_replay_frames = 8;
    let mut recovered =
        NativeSceneWorker::new(recovery_config, program).map_err(|e| fail(e.to_string()))?;
    restore(&mut recovered, checkpoint.clone())?;
    let mut next_png = Vec::new();
    for frame in 601..=604 {
        let expected = serial
            .next_frame()
            .map_err(|e| fail(e.to_string()))?
            .ok_or_else(|| fail("serial continuation ended early"))?;
        let actual_png = png(&mut recovered, frame)?;
        if actual_png != png(&mut source, frame)? {
            return Err(fail(
                "restored native pixels differ from uninterrupted pixels",
            ));
        }
        let owner = recovered
            .program()
            .ok_or_else(|| fail("restored owner is absent"))?;
        if owner.preview().scene().time() != expected.time()
            || owner.preview().scene().play_count() != serial.preview().scene().play_count()
            || owner
                .preview()
                .stage()
                .snapshot()
                .to_bytes()
                .map_err(|e| fail(e.to_string()))?
                != expected
                    .state()
                    .to_bytes()
                    .map_err(|e| fail(e.to_string()))?
        {
            return Err(fail(
                "restored wait lost geometry, clock or its pending epilogue",
            ));
        }
        next_png = actual_png;
    }
    // Restore the committed frame again: an uncommitted preview must not be
    // substituted for the journal's verified starting state.
    restore(&mut recovered, checkpoint)?;
    commit(&mut source, 605, &mut journal)?;
    commit(&mut source, 608, &mut journal)?;
    let expected_hashes: Vec<_> = journal.entries()[1..]
        .iter()
        .map(|entry| entry.state_hash)
        .collect();
    let WorkerResponse::ReplayComplete {
        from_entry,
        state_hashes,
    } = recovered
        .handle(SupervisorRequest::ReplayJournal(JournalReplay {
            scene: NAME.into(),
            from_entry: 1,
            through_entry: 3,
            journal: journal.to_bytes().map_err(|e| fail(e.to_string()))?,
        }))
        .map_err(|e| fail(e.to_string()))?
    else {
        return Err(fail("registered native journal suffix did not finish"));
    };
    if from_entry != 1 || state_hashes != expected_hashes {
        return Err(fail(
            "registered native suffix changed canonical state hashes",
        ));
    }
    let suffix_png = png(&mut recovered, 608)?;
    if suffix_png != png(&mut source, 608)? {
        return Err(fail("journal suffix continuation changed rendered pixels"));
    }
    let decoded = fmn_codec::decode_png(&suffix_png, &fmn_codec::PngLimits::default())
        .map_err(|e| fail(e.to_string()))?;
    if (decoded.width, decoded.height) != (96, 64) {
        return Err(fail("restored native frame dimensions changed"));
    }
    ctx.event(
        LogEvent::new("e2e.studio.registered_checkpoint")
            .field("checkpoint_frame", 600_u64)
            .field("work_budget", 8_u64)
            .field("continued_frames", 4_u64)
            .field("suffix_entries", 2_u64)
            .field("pure_suffix_frames", pure_suffix_frames)
            .field("pure_suffix_jumps", 1_u64)
            .field("restore_mode", "checkpoint")
            .field("state_and_pixels_equal", "true"),
    );
    Ok(RunOutcome::ok()
        .with_counter("studio_registered_checkpoint_restores", 2)
        .with_counter("studio_registered_checkpoint_frames", 4)
        .with_counter("studio_registered_checkpoint_suffix_entries", 2)
        .with_counter("studio_restored_pure_wait_frames", pure_suffix_frames)
        .with_counter("studio_restored_pure_wait_jumps", 1)
        .with_artifact("native_resume_checkpoint.bin", state)
        .with_artifact("native_resume_next.png", next_png)
        .with_artifact("native_resume_suffix.png", suffix_png))
}

fn drawing_program(writing: bool) -> Result<NativeSceneProgram, ServiceError> {
    let mut scene = Scene::new(RuntimeConfig::default(), 71).map_err(service_error)?;
    let rectangle = fmn_library::Rectangle::new()
        .width(0.8)
        .height(0.6)
        .build()
        .map_err(service_error)?;
    let root = scene
        .add_mobject(fmn_mobject::Mobject::group(vec![
            fmn_library::Circle::new().radius(0.4).build().into(),
            rectangle.into(),
        ]))
        .map_err(service_error)?;
    let children = scene.stage().get(root).unwrap().submobjects().to_vec();
    scene.stage_mut().shift(children[0], [-0.7, 0.0, 0.0]);
    scene.stage_mut().shift(children[1], [0.7, 0.0, 0.0]);
    scene.stage_mut().set_fill(
        root,
        Some(fmn_core::constants::BLUE_C),
        Some(0.8),
        None,
        true,
    );
    let mut animation = if writing {
        fmn_anim::write(scene.stage(), root)
    } else {
        fmn_anim::DrawBorderThenFill::new(root)
            .with_stroke_color(Some([0.9, 0.2, 0.4]))
            .with_stroke_width(3.5)
    };
    if writing {
        // Checkpoint both sides of a reversal through the drawing/filling
        // boundary; a resumed carrier must preserve each member's phase.
        animation.state_mut().config.rate_func =
            fmn_anim::RateFunc::Catalog(fmn_core::rate::CatalogRate::ThereAndBack);
    }
    NativeSceneProgram::new(
        scene,
        vec![
            NativeSegment::Play {
                animations: vec![Box::new(animation)],
                overrides: fmn_scene::PlayOverrides {
                    run_time_frames: Some(16),
                    ..fmn_scene::PlayOverrides::default()
                },
            },
            NativeSegment::WaitFrames { frames: 2 },
        ],
        18,
    )
}

fn group_program(nested: bool) -> Result<NativeSceneProgram, ServiceError> {
    let mut scene = Scene::new(RuntimeConfig::default(), 73).map_err(service_error)?;
    let drawn = scene
        .add_mobject(fmn_mobject::Mobject::group(vec![
            fmn_library::Circle::new().radius(0.25).build().into(),
            fmn_library::Circle::new().radius(0.4).build().into(),
        ]))
        .map_err(service_error)?;
    let children = scene.stage().get(drawn).unwrap().submobjects().to_vec();
    scene.stage_mut().shift(children[0], [-1.0, -0.5, 0.0]);
    scene.stage_mut().shift(children[1], [-1.0, 0.5, 0.0]);
    scene.stage_mut().set_fill(
        drawn,
        Some(fmn_core::constants::BLUE_C),
        Some(0.8),
        None,
        true,
    );
    let rotating = scene
        .add_mobject(
            fmn_library::Rectangle::new()
                .width(0.8)
                .height(0.3)
                .build()
                .map_err(service_error)?,
        )
        .map_err(service_error)?;
    scene.stage_mut().shift(rotating, [0.8, 0.4, 0.0]);
    let removed = scene
        .add_mobject(fmn_library::Circle::new().radius(0.3).build())
        .map_err(service_error)?;
    scene.stage_mut().shift(removed, [0.8, -0.5, 0.0]);

    let mut drawing = fmn_anim::write(scene.stage(), drawn);
    drawing.state_mut().config.run_time_frames = Some(9);
    let rotation = fmn_anim::Rotating::new(rotating)
        .with_angle(2.4)
        .with_about_point([0.8, 0.4, 0.0])
        .with_config(fmn_anim::AnimConfig {
            run_time_frames: Some(11),
            final_alpha_value: 0.35,
            ..fmn_anim::AnimConfig::default()
        });
    let mut fade = fmn_anim::v_fade_out(removed);
    fade.state_mut().config.run_time_frames = Some(7);
    let group = if nested {
        let inner = fmn_anim::AnimationGroup::with_lag_ratio(
            scene.stage_mut(),
            vec![Box::new(drawing), Box::new(rotation)],
            0.35,
        )
        .map_err(service_error)?
        .with_run_time_frames(11);
        fmn_anim::lagged_start(scene.stage_mut(), vec![Box::new(inner), Box::new(fade)])
            .map_err(service_error)?
            .with_duration_scale(0.75)
            .with_rate_func(fmn_anim::RateFunc::Catalog(
                fmn_core::rate::CatalogRate::ThereAndBack,
            ))
    } else {
        fmn_anim::AnimationGroup::with_lag_ratio(
            scene.stage_mut(),
            vec![Box::new(drawing), Box::new(rotation), Box::new(fade)],
            0.4,
        )
        .map_err(service_error)?
    };
    NativeSceneProgram::new(
        scene,
        vec![
            NativeSegment::Play {
                animations: vec![Box::new(group)],
                overrides: fmn_scene::PlayOverrides {
                    run_time_frames: Some(16),
                    ..fmn_scene::PlayOverrides::default()
                },
            },
            NativeSegment::WaitFrames { frames: 2 },
        ],
        18,
    )
}

pub(super) fn run_drawing(ctx: &mut RunCtx) -> Result<RunOutcome, ScenarioError> {
    run_prepared_checkpoints(ctx, drawing_program, "drawing", &[4, 9, 16])
}

pub(super) fn run_groups(ctx: &mut RunCtx) -> Result<RunOutcome, ScenarioError> {
    run_prepared_checkpoints(ctx, group_program, "group", &[4, 9, 16])
}

fn method_program(nested: bool) -> Result<NativeSceneProgram, ServiceError> {
    let mut scene = Scene::new(RuntimeConfig::default(), 83).map_err(service_error)?;
    let root = scene
        .add_mobject(fmn_mobject::Mobject::group(vec![
            fmn_library::Circle::new().radius(0.2).build().into(),
            fmn_library::Circle::new().radius(0.35).build().into(),
        ]))
        .map_err(service_error)?;
    let children = scene.stage().get(root).unwrap().submobjects().to_vec();
    scene.stage_mut().shift(children[0], [-0.8, -0.4, 0.0]);
    scene.stage_mut().shift(children[1], [-0.8, 0.4, 0.0]);
    scene.stage_mut().set_fill(
        root,
        Some(fmn_core::constants::BLUE_C),
        Some(0.8),
        None,
        true,
    );
    let builder = root
        .animate()
        .set_anim_args(fmn_mobject::AnimateArgs {
            path_arc: Some(0.75),
            lag_ratio: Some(0.2),
            ..fmn_mobject::AnimateArgs::default()
        })
        .map_err(service_error)?
        .shift([1.6, 0.2, 0.0])
        .map_err(service_error)?
        .scale(0.6)
        .map_err(service_error)?
        .set_opacity(0.4)
        .map_err(service_error)?;
    let mut animation =
        fmn_anim::prepare_animation(builder, scene.stage_mut()).map_err(service_error)?;
    // Finishing must apply this value once, after the final emitted sample.
    animation.state_mut().config.final_alpha_value = 0.35;
    if nested {
        let inner = fmn_anim::AnimationGroup::new(scene.stage_mut(), vec![animation])
            .map_err(service_error)?;
        animation = Box::new(
            fmn_anim::AnimationGroup::new(scene.stage_mut(), vec![Box::new(inner)])
                .map_err(service_error)?,
        );
    }
    NativeSceneProgram::new(
        scene,
        vec![
            NativeSegment::Play {
                animations: vec![animation],
                overrides: fmn_scene::PlayOverrides {
                    run_time_frames: Some(16),
                    ..fmn_scene::PlayOverrides::default()
                },
            },
            NativeSegment::WaitFrames { frames: 2 },
        ],
        18,
    )
}

pub(super) fn run_methods(ctx: &mut RunCtx) -> Result<RunOutcome, ScenarioError> {
    run_prepared_checkpoints(ctx, method_program, "method", &[4, 9, 16])
}

fn matching_program(nested: bool) -> Result<NativeSceneProgram, ServiceError> {
    let mut scene = Scene::new(RuntimeConfig::default(), 97).map_err(service_error)?;
    let source = scene
        .add_mobject(fmn_mobject::Mobject::group(vec![
            fmn_library::Circle::new().radius(0.25).build().into(),
            fmn_library::Rectangle::new()
                .width(0.6)
                .height(0.4)
                .build()
                .map_err(service_error)?
                .into(),
        ]))
        .map_err(service_error)?;
    let target = scene.stage_mut().add(fmn_mobject::Mobject::group(vec![
        fmn_library::Circle::new().radius(0.35).build().into(),
        fmn_library::Circle::new().radius(0.15).build().into(),
    ]));
    for (root, x, color) in [
        (source, -0.7, fmn_core::constants::BLUE_C),
        (target, 0.7, fmn_core::constants::RED_C),
    ] {
        let children = scene.stage().get(root).unwrap().submobjects().to_vec();
        scene.stage_mut().shift(children[0], [x, 0.4, 0.0]);
        scene.stage_mut().shift(children[1], [x, -0.4, 0.0]);
        scene
            .stage_mut()
            .set_fill(root, Some(color), Some(0.8), None, true);
    }
    // One matched circle, one disappearing rectangle and one appearing
    // circle retain the original target's publication for the cleanup step.
    let matching = fmn_anim::TransformMatchingParts::new(scene.stage_mut(), source, target)
        .map_err(service_error)?;
    let animation: Box<dyn Animation> = if nested {
        Box::new(
            fmn_anim::AnimationGroup::new(scene.stage_mut(), vec![Box::new(matching)])
                .map_err(service_error)?,
        )
    } else {
        Box::new(matching)
    };
    NativeSceneProgram::new(
        scene,
        vec![
            NativeSegment::Play {
                animations: vec![animation],
                overrides: fmn_scene::PlayOverrides {
                    run_time_frames: Some(16),
                    ..fmn_scene::PlayOverrides::default()
                },
            },
            NativeSegment::WaitFrames { frames: 2 },
        ],
        18,
    )
}

pub(super) fn run_matching(ctx: &mut RunCtx) -> Result<RunOutcome, ScenarioError> {
    run_prepared_checkpoints(ctx, matching_program, "matching", &[4, 9, 16])
}

fn padding_program(matching: bool) -> Result<NativeSceneProgram, ServiceError> {
    let mut scene = Scene::new(RuntimeConfig::default(), 103).map_err(service_error)?;
    let source = scene
        .add_mobject(fmn_mobject::Mobject::group(vec![
            fmn_library::Circle::new().radius(0.25).build().into(),
        ]))
        .map_err(service_error)?;
    let target = scene.stage_mut().add(fmn_mobject::Mobject::group(vec![
        fmn_library::Circle::new().radius(0.35).build().into(),
        fmn_library::Circle::new().radius(0.15).build().into(),
    ]));
    for (root, x, color) in [
        (source, -0.7, fmn_core::constants::BLUE_C),
        (target, 0.7, fmn_core::constants::RED_C),
    ] {
        let children = scene.stage().get(root).unwrap().submobjects().to_vec();
        for (index, child) in children.into_iter().enumerate() {
            scene
                .stage_mut()
                .shift(child, [x, 0.4 - 0.8 * index as f64, 0.0]);
        }
        scene
            .stage_mut()
            .set_fill(root, Some(color), Some(0.8), None, true);
    }
    // Both variants must align one source child with two target children.
    // The resulting invisible copy's source identity is part of the saved
    // scene even after the matching wrapper publishes its original target.
    let mut animation: Box<dyn Animation> = if matching {
        Box::new(
            fmn_anim::TransformMatchingParts::with_matched_pairs(
                scene.stage_mut(),
                source,
                target,
                &[(source, target)],
            )
            .map_err(service_error)?,
        )
    } else {
        Box::new(fmn_anim::Transform::new(source, target).with_path_arc(0.75, [0.0, 0.0, 1.0]))
    };
    animation.state_mut().config.run_time_frames = Some(16);
    animation.state_mut().config.final_alpha_value = 0.35;
    if matching {
        animation = Box::new(
            fmn_anim::AnimationGroup::new(scene.stage_mut(), vec![animation])
                .map_err(service_error)?,
        );
    }
    NativeSceneProgram::new(
        scene,
        vec![
            NativeSegment::Play {
                animations: vec![animation],
                overrides: fmn_scene::PlayOverrides::default(),
            },
            NativeSegment::WaitFrames { frames: 2 },
        ],
        18,
    )
}

pub(super) fn run_padding(ctx: &mut RunCtx) -> Result<RunOutcome, ScenarioError> {
    run_prepared_checkpoints(ctx, padding_program, "padding", &[4, 9, 16])
}

fn motion_program(pieces: bool) -> Result<NativeSceneProgram, ServiceError> {
    motion_program_with_path(pieces, false)
}

fn live_motion_program(pieces: bool) -> Result<NativeSceneProgram, ServiceError> {
    motion_program_with_path(pieces, true)
}

fn motion_program_with_path(pieces: bool, live: bool) -> Result<NativeSceneProgram, ServiceError> {
    let mut scene = Scene::new(RuntimeConfig::default(), 79).map_err(service_error)?;
    let moving = scene
        .add_mobject(fmn_library::Circle::new().radius(0.13).build())
        .map_err(service_error)?;
    scene.stage_mut().set_fill(
        moving,
        Some(fmn_core::constants::YELLOW),
        Some(1.0),
        None,
        true,
    );
    // In captured mode these world coordinates never pass through an f32
    // Stage buffer. Its carrier must retain them, including their low bits.
    let points = vec![
        [-1.123_456_789_012_3, -0.4, 0.0],
        [0.234_567_890_123_4, -1.8, 0.0],
        [1.345_678_901_234_5, -0.4, 0.0],
    ];
    let mut path_animation: Option<Box<dyn Animation>> = None;
    let motion = if live {
        let path = scene
            .add_mobject(fmn_mobject::Mobject::vector_from_points(&points))
            .map_err(service_error)?;
        let target = scene.stage_mut().copy_family(path).map_err(service_error)?;
        scene.stage_mut().shift(target, [0.7, 0.35, 0.0]);
        path_animation = Some(Box::new(
            fmn_anim::Transform::new(path, target).with_config(fmn_anim::AnimConfig {
                run_time_frames: Some(14),
                rate_func: fmn_anim::RateFunc::linear(),
                ..fmn_anim::AnimConfig::default()
            }),
        ));
        fmn_anim::MoveAlongPath::new(moving, path)
    } else {
        let path = fmn_mobject::path_sampling::PathObservation::from_world_points(points)
            .map_err(service_error)?;
        fmn_anim::MoveAlongPath::from_observation(moving, path)
    }
    .with_config(fmn_anim::AnimConfig {
        run_time_frames: Some(12),
        rate_func: fmn_anim::RateFunc::Catalog(fmn_core::rate::CatalogRate::ThereAndBack),
        ..fmn_anim::AnimConfig::default()
    });

    let source = scene
        .add_mobject(fmn_mobject::Mobject::group(vec![
            fmn_library::Circle::new().radius(0.2).build().into(),
            fmn_library::Circle::new().radius(0.3).build().into(),
        ]))
        .map_err(service_error)?;
    let children = scene.stage().get(source).unwrap().submobjects().to_vec();
    scene.stage_mut().shift(children[0], [-0.8, 0.5, 0.0]);
    scene.stage_mut().shift(children[1], [-0.2, 0.5, 0.0]);
    scene.stage_mut().set_fill(
        source,
        Some(fmn_core::constants::BLUE_C),
        Some(0.8),
        None,
        true,
    );
    // The real target is absent from scene roots until the crossfade's
    // cleanup. Restoring the carrier must preserve this pending transition.
    let target = scene.stage_mut().add(
        fmn_library::Rectangle::new()
            .width(1.0)
            .height(0.5)
            .build()
            .map_err(service_error)?,
    );
    scene.stage_mut().shift(target, [0.7, 0.5, 0.0]);
    scene.stage_mut().set_fill(
        target,
        Some(fmn_core::constants::RED_C),
        Some(0.7),
        None,
        true,
    );
    let fade = if pieces {
        fmn_anim::fade_transform_pieces(scene.stage_mut(), source, target)
    } else {
        fmn_anim::fade_transform(scene.stage_mut(), source, target)
    }
    .map_err(service_error)?
    .with_stretch(!pieces)
    .with_dim_to_match(0)
    .with_config(fmn_anim::AnimConfig {
        run_time_frames: Some(14),
        ..fmn_anim::AnimConfig::default()
    });
    let mut members: Vec<Box<dyn Animation>> = Vec::new();
    if let Some(path_animation) = path_animation {
        // Update the actual source before each follower sample. A restored
        // path handle must observe these changes, not a captured old curve.
        members.push(path_animation);
    }
    members.extend([Box::new(motion) as Box<dyn Animation>, Box::new(fade)]);
    let group = fmn_anim::AnimationGroup::with_lag_ratio(scene.stage_mut(), members, 0.2)
        .map_err(service_error)?;
    NativeSceneProgram::new(
        scene,
        vec![
            NativeSegment::Play {
                animations: vec![Box::new(group)],
                overrides: fmn_scene::PlayOverrides {
                    run_time_frames: Some(16),
                    ..fmn_scene::PlayOverrides::default()
                },
            },
            NativeSegment::WaitFrames { frames: 2 },
        ],
        18,
    )
}

pub(super) fn run_motion(ctx: &mut RunCtx) -> Result<RunOutcome, ScenarioError> {
    let mut outcome = run_prepared_checkpoints(ctx, motion_program, "motion", &[4, 9, 16])?;
    let live = run_prepared_checkpoints(ctx, live_motion_program, "live_motion", &[4, 9, 16])?;
    outcome.counters.extend(live.counters);
    outcome.artifacts.extend(live.artifacts);
    Ok(outcome)
}

fn exact_rate_setup(
    nested: bool,
    rate: fmn_anim::RateFunc,
) -> Result<(Scene, Vec<Box<dyn Animation>>), ServiceError> {
    let mut scene = Scene::new(RuntimeConfig::default(), 101).map_err(service_error)?;
    let root = scene
        .add_mobject(fmn_mobject::Mobject::group(vec![
            fmn_library::Circle::new().radius(0.15).build().into(),
            fmn_library::Circle::new().radius(0.25).build().into(),
            fmn_library::Circle::new().radius(0.35).build().into(),
        ]))
        .map_err(service_error)?;
    let children = scene.stage().get(root).unwrap().submobjects().to_vec();
    for (index, child) in children.into_iter().enumerate() {
        scene
            .stage_mut()
            .shift(child, [index as f64 - 1.0, 0.2 * index as f64, 0.0]);
    }
    scene.stage_mut().set_fill(
        root,
        Some(fmn_core::constants::BLUE_C),
        Some(0.8),
        None,
        true,
    );
    let rotation = fmn_anim::Rotating::new(root)
        .with_angle(2.4)
        .with_about_point([0.0, 0.0, 0.0])
        .with_config(fmn_anim::AnimConfig {
            run_time_frames: Some(16),
            rate_func: rate.clone(),
            lag_ratio: 0.18,
            final_alpha_value: 0.375,
            ..fmn_anim::AnimConfig::default()
        });
    let animation: Box<dyn Animation> = if nested {
        let inner = fmn_anim::AnimationGroup::new(scene.stage_mut(), vec![Box::new(rotation)])
            .map_err(service_error)?
            .with_run_time_frames(16)
            .with_rate_func(rate.clone().squish(0.1, 0.9));
        Box::new(
            fmn_anim::AnimationGroup::new(scene.stage_mut(), vec![Box::new(inner)])
                .map_err(service_error)?
                .with_run_time_frames(16)
                .with_rate_func(rate),
        )
    } else {
        Box::new(rotation)
    };
    Ok((scene, vec![animation]))
}

fn exact_rate_program(nested: bool) -> Result<NativeSceneProgram, ServiceError> {
    let collector = fmn_anim::rate_table::RateSampler::new(4096, |alpha| {
        Ok(if alpha < 0.375 {
            alpha * alpha
        } else if alpha < 0.625 {
            0.8
        } else {
            alpha
        })
    });
    // Rehearse the actual driver, including nested timing, begin and finish.
    // A uniform grid cannot describe every argument used by this lifecycle.
    let (mut rehearsal, mut animations) =
        exact_rate_setup(nested, fmn_anim::RateFunc::Preparing(collector.clone()))?;
    let mut clock = fmn_anim::RationalFrameClock::new(30).map_err(service_error)?;
    let rng = fmn_core::rng::RngRoot::from_seed(101);
    let mut open = fmn_anim::open_play(rehearsal.stage_mut(), &clock, &mut animations)
        .map_err(service_error)?;
    let frames = open.report().n_frames;
    fmn_anim::advance_play(
        rehearsal.stage_mut(),
        &mut clock,
        &rng,
        &mut animations,
        &mut open,
        frames,
        &mut |_| {},
    )
    .map_err(service_error)?;
    fmn_anim::finish_open_play(rehearsal.stage_mut(), &mut animations, open)
        .map_err(service_error)?;
    let rate = collector.finish().map_err(service_error)?;
    let (scene, animations) = exact_rate_setup(nested, rate)?;
    NativeSceneProgram::new(
        scene,
        vec![
            NativeSegment::Play {
                animations,
                overrides: fmn_scene::PlayOverrides::default(),
            },
            NativeSegment::WaitFrames { frames: 2 },
        ],
        18,
    )
}

pub(super) fn run_exact_rates(ctx: &mut RunCtx) -> Result<RunOutcome, ScenarioError> {
    run_prepared_checkpoints(ctx, exact_rate_program, "exact_rate", &[4, 9, 16])
}

fn indication_program(one_by_one: bool) -> Result<NativeSceneProgram, ServiceError> {
    let mut scene = Scene::new(RuntimeConfig::default(), 83).map_err(service_error)?;
    let revealed = scene
        .add_mobject(fmn_mobject::Mobject::group(vec![
            fmn_library::Circle::new().radius(0.2).build().into(),
            fmn_library::Circle::new().radius(0.25).build().into(),
            fmn_library::Circle::new().radius(0.3).build().into(),
        ]))
        .map_err(service_error)?;
    let children = scene.stage().get(revealed).unwrap().submobjects().to_vec();
    for (child, y) in children.into_iter().zip([-0.7, 0.0, 0.7]) {
        scene.stage_mut().shift(child, [-1.1, y, 0.0]);
    }
    scene.stage_mut().set_fill(
        revealed,
        Some(fmn_core::constants::BLUE_C),
        Some(0.8),
        None,
        true,
    );
    let wiggled = scene
        .add_mobject(
            fmn_library::Rectangle::new()
                .width(0.7)
                .height(0.4)
                .build()
                .map_err(service_error)?,
        )
        .map_err(service_error)?;
    let flashed = scene
        .add_mobject(fmn_library::Circle::new().radius(0.4).build())
        .map_err(service_error)?;
    scene.stage_mut().shift(flashed, [1.1, 0.0, 0.0]);
    let mut reveal = if one_by_one {
        fmn_anim::show_submobjects_one_by_one(scene.stage(), revealed)
    } else {
        fmn_anim::show_increasing_subsets(scene.stage(), revealed)
    }
    .map_err(service_error)?;
    reveal.state_mut().config.rate_func =
        fmn_anim::RateFunc::Catalog(fmn_core::rate::CatalogRate::ThereAndBack);
    let wiggle = fmn_anim::WiggleOutThenIn::new(wiggled)
        .with_scale_value(1.35)
        .with_rotation_angle(0.45)
        .with_n_wiggles(2.5)
        .with_scale_about_point([0.0, -0.1, 0.0])
        .with_rotate_about_point([0.1, 0.0, 0.0]);
    let flash = fmn_anim::VShowPassingFlash::new(flashed)
        .with_time_width(0.6)
        .with_taper_width(0.2);
    let inner =
        fmn_anim::AnimationGroup::new(scene.stage_mut(), vec![Box::new(wiggle), Box::new(flash)])
            .map_err(service_error)?;
    let group =
        fmn_anim::AnimationGroup::new(scene.stage_mut(), vec![Box::new(reveal), Box::new(inner)])
            .map_err(service_error)?;
    NativeSceneProgram::new(
        scene,
        vec![
            NativeSegment::Play {
                animations: vec![Box::new(group)],
                overrides: fmn_scene::PlayOverrides {
                    run_time_frames: Some(16),
                    ..fmn_scene::PlayOverrides::default()
                },
            },
            NativeSegment::WaitFrames { frames: 2 },
        ],
        18,
    )
}

pub(super) fn run_indications(ctx: &mut RunCtx) -> Result<RunOutcome, ScenarioError> {
    run_prepared_checkpoints(ctx, indication_program, "indication", &[4, 9, 16])
}

fn schedule_program(empty_wait: bool) -> Result<NativeSceneProgram, ServiceError> {
    let mut scene = Scene::new(RuntimeConfig::default(), 79).map_err(service_error)?;
    let drawn = scene
        .add_mobject(
            fmn_library::Rectangle::new()
                .width(0.9)
                .height(0.5)
                .build()
                .map_err(service_error)?,
        )
        .map_err(service_error)?;
    scene.stage_mut().shift(drawn, [-0.7, 0.0, 0.0]);
    scene.stage_mut().set_fill(
        drawn,
        Some(fmn_core::constants::BLUE_C),
        Some(0.8),
        None,
        true,
    );
    let removed = scene
        .add_mobject(fmn_library::Circle::new().radius(0.3).build())
        .map_err(service_error)?;
    scene.stage_mut().shift(removed, [0.7, 0.0, 0.0]);
    let drawing = fmn_anim::write(scene.stage(), drawn);
    // The second play must take its begin-state after Write has completed its
    // drawing/filling lifecycle. Constructing a future group is not beginning
    // it: a restored early checkpoint must retain this distinction.
    let rotation = fmn_anim::Rotating::new(drawn)
        .with_angle(1.7)
        .with_about_point([-0.7, 0.0, 0.0])
        .with_config(fmn_anim::AnimConfig {
            run_time_frames: Some(5),
            final_alpha_value: 0.6,
            ..fmn_anim::AnimConfig::default()
        });
    let mut fade = fmn_anim::v_fade_out(removed);
    fade.state_mut().config.run_time_frames = Some(3);
    let inner = fmn_anim::AnimationGroup::with_lag_ratio(
        scene.stage_mut(),
        vec![Box::new(rotation), Box::new(fade)],
        0.4,
    )
    .map_err(service_error)?;
    let group =
        fmn_anim::lagged_start(scene.stage_mut(), vec![Box::new(inner)]).map_err(service_error)?;
    let mut segments = vec![NativeSegment::Play {
        animations: vec![Box::new(drawing)],
        overrides: fmn_scene::PlayOverrides {
            run_time_frames: Some(6),
            ..fmn_scene::PlayOverrides::default()
        },
    }];
    if empty_wait {
        // This consumes a program segment and a play count without consuming
        // a frame. It must run once when leaving the restored first play.
        segments.push(NativeSegment::WaitFrames { frames: 0 });
    }
    segments.extend([
        NativeSegment::WaitFrames { frames: 2 },
        NativeSegment::Play {
            animations: vec![Box::new(group)],
            overrides: fmn_scene::PlayOverrides {
                run_time_frames: Some(7),
                ..fmn_scene::PlayOverrides::default()
            },
        },
        NativeSegment::WaitFrames { frames: 3 },
    ]);
    NativeSceneProgram::new(scene, segments, 18)
}

pub(super) fn run_schedules(ctx: &mut RunCtx) -> Result<RunOutcome, ScenarioError> {
    // Exercise an earlier play, its pending epilogue, an intermediate wait,
    // and that wait's pending epilogue. Every continuation then crosses the
    // later nested play and verifies all remaining native state and pixels.
    run_prepared_checkpoints(ctx, schedule_program, "schedule", &[3, 6, 7, 8])
}

fn future_native_program(matching: bool) -> Result<NativeSceneProgram, ServiceError> {
    native_succession_program(matching, false)
}

fn active_succession_program(nested: bool) -> Result<NativeSceneProgram, ServiceError> {
    native_succession_program(false, nested)
}

fn native_succession_program(
    matching: bool,
    nested: bool,
) -> Result<NativeSceneProgram, ServiceError> {
    let mut scene = Scene::new(RuntimeConfig::default(), 89).map_err(service_error)?;
    let root = scene
        .add_mobject(fmn_mobject::Mobject::group(vec![
            fmn_library::Circle::new().radius(0.2).build().into(),
            fmn_library::Rectangle::new()
                .width(0.6)
                .height(0.4)
                .build()
                .map_err(service_error)?
                .into(),
        ]))
        .map_err(service_error)?;
    let children = scene.stage().get(root).unwrap().submobjects().to_vec();
    scene.stage_mut().shift(children[0], [-0.8, -0.4, 0.0]);
    scene.stage_mut().shift(children[1], [-0.8, 0.4, 0.0]);
    scene.stage_mut().set_fill(
        root,
        Some(fmn_core::constants::BLUE_C),
        Some(0.8),
        None,
        true,
    );
    let target = scene.stage_mut().copy_family(root).map_err(service_error)?;
    scene.stage_mut().shift(target, [1.6, 0.2, 0.0]);
    // Both plans are built before Write temporarily changes the source's
    // drawing state. Their later begin hooks must still run just in time.
    let future: Box<dyn Animation> = if matching {
        Box::new(
            fmn_anim::TransformMatchingParts::new(scene.stage_mut(), root, target)
                .map_err(service_error)?,
        )
    } else {
        let intermediate = scene.stage_mut().copy_family(root).map_err(service_error)?;
        scene.stage_mut().shift(intermediate, [0.7, -0.2, 0.0]);
        let first =
            fmn_anim::Transform::new(root, intermediate).with_config(fmn_anim::AnimConfig {
                run_time_frames: Some(3),
                ..fmn_anim::AnimConfig::default()
            });
        let second = fmn_anim::Transform::new(root, target).with_config(fmn_anim::AnimConfig {
            run_time_frames: Some(4),
            ..fmn_anim::AnimConfig::default()
        });
        let succession =
            fmn_anim::Succession::new(scene.stage_mut(), vec![Box::new(first), Box::new(second)])
                .map_err(service_error)?;
        if nested {
            Box::new(
                fmn_anim::AnimationGroup::new(scene.stage_mut(), vec![Box::new(succession)])
                    .map_err(service_error)?,
            )
        } else {
            Box::new(succession)
        }
    };
    let drawing = fmn_anim::write(scene.stage(), root);
    NativeSceneProgram::new(
        scene,
        vec![
            NativeSegment::Play {
                animations: vec![Box::new(drawing)],
                overrides: fmn_scene::PlayOverrides {
                    run_time_frames: Some(6),
                    ..fmn_scene::PlayOverrides::default()
                },
            },
            NativeSegment::WaitFrames { frames: 2 },
            NativeSegment::Play {
                animations: vec![future],
                overrides: fmn_scene::PlayOverrides {
                    run_time_frames: Some(7),
                    ..fmn_scene::PlayOverrides::default()
                },
            },
            NativeSegment::WaitFrames { frames: 3 },
        ],
        18,
    )
}

pub(super) fn run_future_native(ctx: &mut RunCtx) -> Result<RunOutcome, ScenarioError> {
    run_prepared_checkpoints(ctx, future_native_program, "future_native", &[3, 6, 7, 8])
}

pub(super) fn run_active_succession(ctx: &mut RunCtx) -> Result<RunOutcome, ScenarioError> {
    run_prepared_checkpoints(
        ctx,
        active_succession_program,
        "active_succession",
        &[9, 10, 12, 15],
    )
}

#[derive(PartialEq)]
struct PreparedFrameObservation {
    snapshot: Vec<u8>,
    frame: u64,
    frames_elapsed: i64,
    fps: u32,
    play_count: u64,
    effects: fmn_scene::EffectClass,
    segment_boundary: bool,
    stage_time: u64,
    frame_shape: [u64; 2],
}

fn prepared_observation(
    worker: &NativeSceneWorker,
) -> Result<PreparedFrameObservation, ScenarioError> {
    let program = worker
        .program()
        .ok_or_else(|| fail("native continuation lost its scene owner"))?;
    let scene = program.preview().scene();
    let stage = scene.stage();
    Ok(PreparedFrameObservation {
        snapshot: stage
            .snapshot()
            .to_bytes()
            .map_err(|error| fail(error.to_string()))?,
        frame: program.frame_index(),
        frames_elapsed: scene.time().frames(),
        fps: scene.fps(),
        play_count: scene.play_count(),
        effects: program.effect_class(),
        segment_boundary: program.at_segment_boundary(),
        stage_time: stage.time().to_bits(),
        frame_shape: stage.frame_shape().map(f64::to_bits),
    })
}

fn run_prepared_checkpoints(
    ctx: &mut RunCtx,
    factory: fn(bool) -> Result<NativeSceneProgram, ServiceError>,
    family: &str,
    saved_frames: &[i64],
) -> Result<RunOutcome, ScenarioError> {
    let mut restored_count = 0;
    let mut matching_frames = 0;
    let mut last_checkpoint = Vec::new();
    let mut last_png = Vec::new();
    for variant in [false, true] {
        for &saved_frame in saved_frames {
            let mut original_config = config();
            original_config.frame_count = 19;
            original_config.checkpoint_frames = 1;
            let mut original =
                NativeSceneWorker::new(original_config.clone(), move || factory(variant))
                    .map_err(|e| fail(e.to_string()))?;
            let mut journal = Journal::new();
            commit(&mut original, saved_frame, &mut journal)?;
            let entry = &journal.entries()[0];
            let state = entry
                .checkpoint
                .clone()
                .ok_or_else(|| fail("native program omitted its checkpoint"))?;
            let expected = prepared_observation(&original)?;
            // Even the shortest saved prefix cannot be replayed under this
            // budget. Recovery must restore the actual prepared lifecycle.
            original_config.max_replay_frames = 1;
            original_config.renderer.threads = 4;
            let mut recovered = NativeSceneWorker::new(original_config, move || factory(variant))
                .map_err(|e| fail(e.to_string()))?;
            recovered
                .handle(SupervisorRequest::RestoreCheckpoint(Checkpoint {
                    scene: NAME.into(),
                    after_entry: 0,
                    state_hash: entry.state_hash,
                    state: state.clone(),
                }))
                .map_err(|e| fail(e.to_string()))?;
            let receipt = recovered
                .last_restore()
                .ok_or_else(|| fail("native program restore omitted its receipt"))?;
            if receipt.mode != NativeRestoreMode::Checkpoint
                || receipt.frame != saved_frame as u64
                || receipt.fallback.is_some()
                || recovered.last_state_hash() != Some(entry.state_hash)
                || prepared_observation(&recovered)? != expected
            {
                return Err(fail(
                    "native play checkpoint replayed or changed its prepared state",
                ));
            }
            restored_count += 1;
            let mut recovered_journal = Journal::new();
            recovered_journal
                .record(entry.try_clone().map_err(|error| fail(error.to_string()))?)
                .map_err(|error| fail(error.to_string()))?;
            for frame in saved_frame + 1..=18 {
                let actual = png(&mut recovered, frame)?;
                let expected = png(&mut original, frame)?;
                let actual_state = prepared_observation(&recovered)?;
                let expected_state = prepared_observation(&original)?;
                if actual != expected || actual_state != expected_state {
                    return Err(fail(format!(
                        "native {family} continuation changed pixels or runtime state at frame {frame}"
                    )));
                }
                matching_frames += 1;
                last_png = actual;
            }
            // The immutable observations above cover every frame. Commit
            // only after the suffix has completed, when the trailing wait is
            // resumable, to also bind the actual RNG and continuation cursor.
            commit(&mut original, 18, &mut journal)?;
            commit(&mut recovered, 18, &mut recovered_journal)?;
            let expected_final = journal.entries().last().unwrap();
            let actual_final = recovered_journal.entries().last().unwrap();
            if actual_final.checkpoint.is_none()
                || actual_final.checkpoint != expected_final.checkpoint
                || actual_final.state_hash != expected_final.state_hash
            {
                return Err(fail(format!(
                    "native {family} continuation changed final canonical checkpoint or RNG state"
                )));
            }
            last_checkpoint = state;
        }
    }
    ctx.event(
        LogEvent::new(&format!("e2e.studio.{family}_checkpoint"))
            .field("checkpoint_restores", restored_count)
            .field("matching_frames", matching_frames)
            .field("threads", "1,4")
            .field("prefix_replays", 0_u64),
    );
    Ok(RunOutcome::ok()
        .with_counter(
            &format!("studio_{family}_checkpoint_restores"),
            restored_count,
        )
        .with_counter(
            &format!("studio_{family}_checkpoint_frames"),
            matching_frames,
        )
        .with_artifact(&format!("native_{family}_checkpoint.bin"), last_checkpoint)
        .with_artifact(&format!("native_{family}_continued.png"), last_png))
}
