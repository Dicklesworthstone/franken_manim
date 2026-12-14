//! Shared front-door adapter: all negotiated CPU formats and real render teams.

#[path = "support/captured_packets.rs"]
mod captured_packets;

use fmn::rendering::{NativeFramePipeline, RenderError};
use fmn_core::color::LinearRgba;
use fmn_frame::convert::{rgba_to_nv12, rgba16f_to_p010, rgba16f_to_rgba8, swap_rb8};
use fmn_frame::{ChromaSiting, ColorRange, FrameBuffer, FrameLayout, PixelFormat};
use fmn_mobject::{Mobject, RecordBuffer, RecordSchema, Stage};
use fmn_output::{EmitterConfig, OrderedEmitter, SinkBinding, SinkWrite};
use fmn_platform::topology::HardwareTopology;
use fmn_render::{
    EngineIdentity, FrameConfig, RetainedFrameRenderer, RetainedFrameRendererConfig, ScreenMap,
    Tiling, Viewport,
};
use fmn_runtime::{ExecutionPlan, OutputPixelFormat, PlanRequest, RenderIntent, SurfaceSpec};
use std::sync::{Arc, Mutex};

fn plan(format: OutputPixelFormat) -> ExecutionPlan {
    let mut surface = SurfaceSpec::lumen(32, 24);
    if format != OutputPixelFormat::Rgba8 {
        surface.working_bytes_per_pixel += 4;
    }
    // Two small processor groups guarantee independent teams even on a
    // single-core CI host, without spawning workstation-sized worker pools.
    let topology = HardwareTopology::from_group_sizes(&[2, 2]).unwrap();
    ExecutionPlan::derive(
        PlanRequest::certified(RenderIntent::Offline, surface, format).with_max_frames_in_flight(3),
        &topology,
        None,
    )
    .unwrap()
}

fn config(plan: &ExecutionPlan) -> RetainedFrameRendererConfig {
    RetainedFrameRendererConfig {
        frame: FrameConfig::new(
            Viewport {
                width: 32,
                height: 24,
            },
            ScreenMap {
                scale: 4.0,
                origin: [16.0, 12.0],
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
            macro_tile: plan.macro_tile,
            fine_tile: plan.fine_tile,
        },
        engine: EngineIdentity::certified(),
        threads: 1,
    }
}

fn shape() -> Mobject {
    let mut records = RecordBuffer::new(RecordSchema::vmobject(), 3).unwrap();
    records.write_range(
        "point",
        0,
        &[-1.5, -1.0, 0.0, 0.0, 1.25, 0.0, 1.5, -1.0, 0.0],
    );
    records.write_range("fill_rgba", 0, &[0.2, 0.6, 1.0, 1.0].repeat(3));
    Mobject::from_buffer(records)
}

/// The serial two-step route for 8-bit wires (the pipeline's fused kernels
/// must reproduce it byte for byte), and the direct binary16 kernel for P010,
/// whose precision beyond eight bits the two-step route would discard.
fn convert_reference(frame: &FrameBuffer, format: PixelFormat) -> Vec<u8> {
    if format == PixelFormat::P010 {
        let mut output = FrameBuffer::new(FrameLayout::tight(format, 32, 24).unwrap());
        rgba16f_to_p010(frame, &mut output, ColorRange::Limited, ChromaSiting::Left).unwrap();
        return output.as_bytes().to_vec();
    }
    let mut rgba = FrameBuffer::new(FrameLayout::tight(PixelFormat::Rgba8, 32, 24).unwrap());
    rgba16f_to_rgba8(frame, &mut rgba).unwrap();
    if format == PixelFormat::Rgba8 {
        return rgba.as_bytes().to_vec();
    }
    let mut output = FrameBuffer::new(FrameLayout::tight(format, 32, 24).unwrap());
    match format {
        PixelFormat::Bgra8 => swap_rb8(&rgba, &mut output),
        PixelFormat::Nv12 => {
            rgba_to_nv12(&rgba, &mut output, ColorRange::Limited, ChromaSiting::Left)
        }
        _ => panic!("not a converted CPU format"),
    }
    .unwrap();
    output.as_bytes().to_vec()
}

#[test]
fn all_cpu_formats_match_serial_lumen_on_multiple_render_teams() {
    for (negotiated, format) in [
        (OutputPixelFormat::Rgba8, PixelFormat::Rgba8),
        (OutputPixelFormat::Bgra8, PixelFormat::Bgra8),
        (OutputPixelFormat::Nv12, PixelFormat::Nv12),
        (OutputPixelFormat::P010, PixelFormat::P010),
    ] {
        let plan = plan(negotiated);
        assert_eq!(plan.render_teams.len(), 2);
        let config = config(&plan);
        let received = Arc::new(Mutex::new(Vec::new()));
        let output = received.clone();
        let emitter = OrderedEmitter::new(
            EmitterConfig::new(
                FrameLayout::tight(format, 32, 24).unwrap(),
                plan.frames_in_flight,
                0,
            )
            .unwrap(),
            vec![SinkBinding::reliable(
                "record",
                move |sequence, frame: &FrameBuffer| {
                    output
                        .lock()
                        .unwrap()
                        .push((sequence, frame.as_bytes().to_vec()));
                    Ok(SinkWrite::Consumed)
                },
            )],
        )
        .unwrap();
        let mut pipeline =
            NativeFramePipeline::new(plan.clone(), config, None, emitter.handle()).unwrap();
        let mut serial = RetainedFrameRenderer::new(config).unwrap();
        let mut stage = Stage::new();
        let mob = stage.add(shape());
        stage.add_to_scene(mob).unwrap();
        let mut expected = Vec::new();
        for sequence in 0..12 {
            serial.render(&stage, 0).unwrap();
            expected.push((sequence, convert_reference(serial.frame(), format)));
            pipeline.capture(&stage, sequence).unwrap();
            stage.shift(mob, [0.1, 0.0, 0.0]);
            if sequence % 4 == 3 {
                let barrier = pipeline.flush().unwrap();
                assert_eq!(
                    (barrier.submitted, barrier.emitted),
                    (sequence + 1, sequence + 1)
                );
                assert_eq!(barrier.outstanding_slots, 0);
                assert_eq!(emitter.stats().published, sequence + 1);
            }
        }
        drop(stage);
        let stats = pipeline.finish().unwrap();
        let report = emitter.finish().unwrap();
        assert_eq!(stats.emitted, 12);
        assert_eq!(stats.barriers, 3);
        assert_eq!(stats.outstanding_slots, 0);
        assert!(stats.max_in_flight <= plan.frames_in_flight);
        assert!(stats.render_team_frames.iter().all(|count| *count > 0));
        assert_eq!(report.stats.outstanding, 0);
        assert_eq!(report.stats.emitted, 12);
        assert_eq!(*received.lock().unwrap(), expected);
        assert_ne!(expected[0].1, expected[11].1);
    }
}

#[test]
fn movie_grade_is_applied_once_after_conversion_on_all_worker_routes() {
    let grade = fmn_frame::VideoColorGrade::new(2.0, 0.5).unwrap();
    for use_camera in [false, true] {
        for (negotiated, format) in [
            (OutputPixelFormat::Rgba8, PixelFormat::Rgba8),
            (OutputPixelFormat::Bgra8, PixelFormat::Bgra8),
            (OutputPixelFormat::Nv12, PixelFormat::Nv12),
            (OutputPixelFormat::P010, PixelFormat::P010),
        ] {
            let plan = plan(negotiated);
            let config = config(&plan);
            let camera = use_camera.then(|| {
                fmn_render::Camera::new(fmn_render::CameraConfig {
                    resolution: (32, 24),
                    background: config.frame.background,
                    ..fmn_render::CameraConfig::default()
                })
                .unwrap()
            });
            let layout = FrameLayout::tight(format, 32, 24).unwrap();
            let received = Arc::new(Mutex::new(Vec::new()));
            let output = received.clone();
            let emitter = OrderedEmitter::new(
                EmitterConfig::new(layout.clone(), plan.frames_in_flight, 0).unwrap(),
                vec![SinkBinding::reliable(
                    "graded-wire",
                    move |sequence, frame: &FrameBuffer| {
                        output
                            .lock()
                            .unwrap()
                            .push((sequence, frame.as_bytes().to_vec()));
                        Ok(SinkWrite::Consumed)
                    },
                )],
            )
            .unwrap();
            let mut pipeline = NativeFramePipeline::new_with_color_grade(
                plan.clone(),
                config,
                camera.clone(),
                emitter.handle(),
                grade.clone(),
            )
            .unwrap();
            let mut serial = RetainedFrameRenderer::new(config).unwrap();
            let mut stage = Stage::new();
            let mob = stage.add(shape());
            stage.add_to_scene(mob).unwrap();
            let mut expected = Vec::new();
            for sequence in 0..12 {
                if let Some(camera) = &camera {
                    serial.render_with_camera(&stage, camera).unwrap();
                } else {
                    serial.render(&stage, 0).unwrap();
                }
                let raw = convert_reference(serial.frame(), format);
                let mut graded = FrameBuffer::new(layout.clone());
                graded.as_bytes_mut().copy_from_slice(&raw);
                grade.apply(&mut graded).unwrap();
                assert_ne!(
                    graded.as_bytes(),
                    raw,
                    "grade must visibly change {format:?}"
                );
                let mut twice = graded.clone();
                grade.apply(&mut twice).unwrap();
                assert_ne!(
                    twice.as_bytes(),
                    graded.as_bytes(),
                    "fixture detects double grading"
                );
                expected.push((sequence, graded.as_bytes().to_vec()));
                pipeline.capture(&stage, sequence).unwrap();
                // Each pair of affine workers sees repeated raw frames before
                // geometry changes. Reused rasters must never compound a grade.
                if sequence % 4 == 3 {
                    pipeline.flush().unwrap();
                    stage.shift(mob, [0.3, 0.0, 0.0]);
                }
            }
            let stats = pipeline.finish().unwrap();
            emitter.finish().unwrap();
            assert_eq!(stats.emitted, 12);
            assert_eq!(stats.outstanding_slots, 0);
            assert!(stats.render_team_frames.iter().all(|count| *count > 0));
            assert_eq!(
                *received.lock().unwrap(),
                expected,
                "camera={use_camera}, {format:?}"
            );
            assert_eq!(expected[0].1, expected[3].1);
            assert_ne!(expected[0].1, expected[11].1);
        }
    }
}

#[test]
fn incompatible_ring_capacity_or_identity_is_refused_before_work() {
    for wrong_ring in [true, false] {
        let plan = plan(OutputPixelFormat::Rgba8);
        let mut config = config(&plan);
        if !wrong_ring {
            config.engine = EngineIdentity::fast();
        }
        let capacity = if wrong_ring { 1 } else { plan.frames_in_flight };
        let emitter = OrderedEmitter::new(
            EmitterConfig::new(
                FrameLayout::tight(PixelFormat::Rgba8, 32, 24).unwrap(),
                capacity,
                0,
            )
            .unwrap(),
            vec![SinkBinding::reliable("unused", |_, _: &FrameBuffer| {
                Ok(SinkWrite::Consumed)
            })],
        )
        .unwrap();
        let error = NativeFramePipeline::new(plan, config, None, emitter.handle());
        assert!(matches!(error, Err(RenderError::InvalidOptions(_))));
        assert_eq!(emitter.stats().reserved, 0);
        emitter.cancel();
        assert!(emitter.finish().is_err());
    }
}

#[test]
fn negotiated_layout_mismatch_fails_closed_without_freezing() {
    let plan = plan(OutputPixelFormat::Rgba8);
    let config = config(&plan);
    let emitter = OrderedEmitter::new(
        EmitterConfig::new(
            FrameLayout::tight(PixelFormat::Bgra8, 32, 24).unwrap(),
            plan.frames_in_flight,
            0,
        )
        .unwrap(),
        vec![SinkBinding::reliable("unused", |_, _: &FrameBuffer| {
            Ok(SinkWrite::Consumed)
        })],
    )
    .unwrap();
    let mut pipeline = NativeFramePipeline::new(plan, config, None, emitter.handle()).unwrap();
    assert!(matches!(
        pipeline.capture(&Stage::new(), 0),
        Err(RenderError::InvalidOptions(_))
    ));
    assert!(pipeline.finish().is_err());
    let failure = emitter.finish().unwrap_err();
    assert_eq!(failure.report.stats.outstanding, 0);
    assert_eq!(failure.report.stats.published, 0);
}

#[test]
fn drain_barriers_never_grant_artifact_publication() {
    use fmn_output::{FrameSink, SinkFailure};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct CommitWitness(Arc<AtomicBool>);
    impl FrameSink for CommitWitness {
        fn write_frame(&mut self, _: u64, _: &FrameBuffer) -> Result<SinkWrite, SinkFailure> {
            Ok(SinkWrite::Consumed)
        }
        fn finish(&mut self) -> Result<(), SinkFailure> {
            self.0.store(true, Ordering::SeqCst);
            Ok(())
        }
    }
    let plan = plan(OutputPixelFormat::Rgba8);
    let config = config(&plan);
    let committed = Arc::new(AtomicBool::new(false));
    let emitter = OrderedEmitter::new(
        EmitterConfig::new(
            FrameLayout::tight(PixelFormat::Rgba8, 32, 24).unwrap(),
            plan.frames_in_flight,
            0,
        )
        .unwrap(),
        vec![SinkBinding::reliable(
            "commit-witness",
            CommitWitness(committed.clone()),
        )],
    )
    .unwrap();
    let mut pipeline = NativeFramePipeline::new(plan, config, None, emitter.handle()).unwrap();
    let mut stage = Stage::new();
    let mob = stage.add(shape());
    stage.add_to_scene(mob).unwrap();
    for sequence in 0..3 {
        pipeline.capture(&stage, sequence).unwrap();
        let barrier = pipeline.flush().unwrap();
        assert_eq!(barrier.emitted, sequence + 1);
        assert!(!committed.load(Ordering::SeqCst));
    }
    let stats = pipeline.finish().unwrap();
    assert_eq!((stats.emitted, stats.barriers), (3, 3));
    assert!(!committed.load(Ordering::SeqCst));
    emitter.finish().unwrap();
    assert!(committed.load(Ordering::SeqCst));
}

// The same real Lumen/output fixture for the callback-free packet handoff.
type CapturedFrames = Arc<Mutex<Vec<(u64, Vec<u8>)>>>;

#[test]
fn delayed_packets_keep_camera_light_geometry_and_origin() {
    assert_eq!(captured_packets::verify_captured_packets().unwrap(), 26);
}

fn packet_pipeline() -> (NativeFramePipeline, OrderedEmitter, CapturedFrames) {
    let plan = plan(OutputPixelFormat::Rgba8);
    let received = Arc::new(Mutex::new(Vec::new()));
    let output = received.clone();
    let emitter = OrderedEmitter::new(
        EmitterConfig::new(
            FrameLayout::tight(PixelFormat::Rgba8, 32, 24).unwrap(),
            plan.frames_in_flight,
            0,
        )
        .unwrap(),
        vec![SinkBinding::reliable(
            "packet-record",
            move |sequence, frame: &FrameBuffer| {
                output
                    .lock()
                    .unwrap()
                    .push((sequence, frame.as_bytes().to_vec()));
                Ok(SinkWrite::Consumed)
            },
        )],
    )
    .unwrap();
    let pipeline =
        NativeFramePipeline::new(plan.clone(), config(&plan), None, emitter.handle()).unwrap();
    (pipeline, emitter, received)
}

#[test]
fn owned_and_journal_shared_packets_match_the_serial_renderer_after_later_edits() {
    use fmn_anim::{FramePacket, RationalFrameClock};
    use fmn_core::rng::RngRoot;

    for shared in [false, true] {
        let (mut pipeline, emitter, received) = packet_pipeline();
        let mut serial =
            RetainedFrameRenderer::new(config(&plan(OutputPixelFormat::Rgba8))).unwrap();
        let mut stage = Stage::new();
        let mob = stage.add(shape());
        stage.add_to_scene(mob).unwrap();
        let mut clock = RationalFrameClock::new(10).unwrap();
        let rng = RngRoot::from_seed(7);
        let mut journal = Vec::new();
        let mut expected = Vec::new();
        for sequence in 0..12 {
            clock.advance_frames(1).unwrap();
            let packet = FramePacket::freeze_barrier(&stage, &clock, &rng);
            serial.render(&packet.materialize_stage(), 0).unwrap();
            expected.push((
                sequence,
                convert_reference(serial.frame(), PixelFormat::Rgba8),
            ));
            if shared {
                journal.push(packet.clone());
            }
            let packet = pipeline.freeze_packet(packet);
            pipeline.capture_packet(packet, sequence).unwrap();
            stage.shift(mob, [0.15, 0.0, 0.0]);
        }
        drop(stage);
        let stats = pipeline.finish().unwrap();
        emitter.finish().unwrap();
        assert_eq!(*received.lock().unwrap(), expected);
        assert_ne!(expected[0].1, expected[11].1);
        assert_eq!(stats.outstanding_slots, 0);
        assert!(stats.render_team_frames.iter().all(|count| *count > 0));
        // The handoff must not consume or mutate the journal's replay states.
        for (index, packet) in journal.iter().enumerate() {
            assert_eq!(packet.frame_index(), index as i64 + 1);
            serial.render(&packet.materialize_stage(), 0).unwrap();
            assert_eq!(
                convert_reference(serial.frame(), PixelFormat::Rgba8),
                expected[index].1
            );
        }
    }
}

#[test]
fn rooted_capture_keeps_shared_placements_and_pixels_without_hidden_history() {
    use fmn_anim::{FramePacket, RationalFrameClock};
    use fmn_core::rng::RngRoot;

    for use_camera in [false, true] {
        let mut one_thread_pixels = None;
        for threads in [1_u32, 4, 16] {
            let plan = ExecutionPlan::derive(
                PlanRequest::certified(
                    RenderIntent::Offline,
                    SurfaceSpec::lumen(32, 24),
                    OutputPixelFormat::Rgba8,
                )
                .with_max_cpu_threads(threads as usize)
                .with_max_frames_in_flight(3),
                &HardwareTopology::from_group_sizes(&[threads]).unwrap(),
                None,
            )
            .unwrap();
            let config = config(&plan);
            let camera = use_camera.then(|| {
                fmn_render::Camera::new(fmn_render::CameraConfig {
                    resolution: (32, 24),
                    background: config.frame.background,
                    ..fmn_render::CameraConfig::default()
                })
                .unwrap()
            });
            let received = Arc::new(Mutex::new(Vec::new()));
            let output = received.clone();
            let emitter = OrderedEmitter::new(
                EmitterConfig::new(
                    FrameLayout::tight(PixelFormat::Rgba8, 32, 24).unwrap(),
                    plan.frames_in_flight,
                    0,
                )
                .unwrap(),
                vec![SinkBinding::reliable(
                    "rooted-capture",
                    move |sequence, frame: &FrameBuffer| {
                        output
                            .lock()
                            .unwrap()
                            .push((sequence, frame.as_bytes().to_vec()));
                        Ok(SinkWrite::Consumed)
                    },
                )],
            )
            .unwrap();
            let mut pipeline =
                NativeFramePipeline::new(plan, config, camera.clone(), emitter.handle()).unwrap();
            let mut serial = RetainedFrameRenderer::new(config).unwrap();
            let mut stage = Stage::new();
            let shared = stage.add(shape());
            let left = stage.add(Mobject::new());
            let right = stage.add(Mobject::new());
            let invisible_parent = stage.add(Mobject::new());
            // These placements precede attachment, so an invisible incoming
            // parent cannot become an extra transform of the shared drawable.
            stage.shift(left, [-0.3, 0.2, 0.0]);
            stage.shift(right, [0.4, -0.1, 0.0]);
            stage.shift(invisible_parent, [100.0, 100.0, 0.0]);
            for parent in [left, right, invisible_parent] {
                stage.attach(parent, shared).unwrap();
            }
            let mut colored = Vec::new();
            for (parent, rgba, shift) in [
                (left, [1.0_f32, 0.1, 0.2, 0.6], [-0.6, 0.3, 0.0]),
                (right, [0.1_f32, 1.0, 0.2, 0.6], [0.6, -0.3, 0.0]),
            ] {
                let mob = stage.add(shape());
                stage
                    .get_mut(mob)
                    .unwrap()
                    .buffer
                    .write_range("fill_rgba", 0, &rgba.repeat(3));
                stage.shift(mob, shift);
                stage.attach(parent, mob).unwrap();
                colored.push(mob);
            }
            // Separate root placements of a shared child are one batch add.
            stage.add_many_to_scene(&[right, left]).unwrap();
            let target = stage.generate_target(shared).unwrap();
            let mut history = Vec::new();
            for _ in 0..1024 {
                let hidden = stage.add(shape());
                stage.add_to_scene(hidden).unwrap();
                stage.remove_from_scene(hidden);
                history.push(hidden);
            }
            let mut clock = RationalFrameClock::new(30).unwrap();
            let rng = RngRoot::from_seed(7);
            let mut expected = Vec::new();
            let mut journal = Vec::new();
            for sequence in 0..6 {
                clock.advance_frames(1).unwrap();
                let visible = stage.freeze_visible_render_state();
                assert_eq!(
                    visible.retained_object_count(),
                    5 + usize::from(sequence >= 3)
                );
                assert!(!visible.materialize().contains(invisible_parent));
                if let Some(camera) = &camera {
                    serial.render_with_camera(&stage, camera).unwrap();
                } else {
                    serial.render(&stage, 0).unwrap();
                }
                expected.push((
                    sequence,
                    convert_reference(serial.frame(), PixelFormat::Rgba8),
                ));
                if sequence % 3 == 0 {
                    pipeline.capture(&stage, sequence).unwrap();
                } else {
                    let packet = FramePacket::freeze_barrier(&stage, &clock, &rng);
                    if sequence % 3 == 2 {
                        journal.push(packet.clone());
                    }
                    let packet = pipeline.freeze_packet(packet);
                    pipeline.capture_packet(packet, sequence).unwrap();
                }
                stage.shift(shared, [0.15, 0.05, 0.0]);
                stage.shift(colored[0], [0.0, -0.1, 0.0]);
                if sequence == 2 {
                    stage.shift(history[0], [-2.0, 0.0, 0.0]);
                    stage.add_to_scene(history[0]).unwrap();
                }
            }
            assert_eq!(stage.target(shared), Some(target));
            assert!(history.iter().all(|&mob| stage.contains(mob)));
            for packet in &journal {
                let replay = packet.materialize_stage();
                assert_eq!(replay.target(shared), Some(target));
                assert!(replay.contains(invisible_parent));
                assert!(history.iter().all(|&mob| replay.contains(mob)));
            }
            drop(stage);
            let stats = pipeline.finish().unwrap();
            emitter.finish().unwrap();
            assert_eq!(stats.emitted, 6);
            assert_eq!(stats.outstanding_slots, 0);
            assert_eq!(*received.lock().unwrap(), expected);
            assert_ne!(expected[0].1, expected[5].1);
            if let Some(previous) = &one_thread_pixels {
                assert_eq!(
                    previous, &expected,
                    "{threads} threads changed certified pixels"
                );
            } else {
                one_thread_pixels = Some(expected);
            }
        }
    }
}

#[test]
fn packet_handoff_releases_non_send_updater_captures_only_on_the_scene_owner() {
    use fmn_anim::{FramePacket, RationalFrameClock};
    use fmn_core::rng::RngRoot;
    use std::cell::Cell;
    use std::rc::Rc;

    struct OwnerDrop {
        thread: std::thread::ThreadId,
        dropped: Rc<Cell<usize>>,
    }
    impl Drop for OwnerDrop {
        fn drop(&mut self) {
            assert_eq!(std::thread::current().id(), self.thread);
            self.dropped.set(self.dropped.get() + 1);
        }
    }
    for shared in [false, true] {
        let (mut pipeline, emitter, received) = packet_pipeline();
        let dropped = Rc::new(Cell::new(0));
        let probe = OwnerDrop {
            thread: std::thread::current().id(),
            dropped: dropped.clone(),
        };
        let mut stage = Stage::new();
        let mob = stage.add(shape());
        stage.add_to_scene(mob).unwrap();
        stage
            .add_updater(
                mob,
                move |_, _| {
                    let _keep_capture = &probe;
                    panic!("render preparation must not execute scene updaters");
                },
                false,
            )
            .unwrap();
        let clock = RationalFrameClock::new(30).unwrap();
        let packet = FramePacket::freeze_barrier(&stage, &clock, &RngRoot::from_seed(7));
        let saved = shared.then(|| packet.clone());
        drop(stage);
        assert_eq!(dropped.get(), 0);
        let packet = pipeline.freeze_packet(packet);
        pipeline.capture_packet(packet, 0).unwrap();
        assert_eq!(dropped.get(), usize::from(!shared));
        drop(saved);
        assert_eq!(dropped.get(), 1);
        pipeline.finish().unwrap();
        emitter.finish().unwrap();
        assert_eq!(received.lock().unwrap().len(), 1);
    }
}

#[test]
fn frozen_scene_compilation_errors_belong_to_prepare_and_release_every_slot() {
    use fmn::rendering::NativeFrameError;
    use fmn_mobject::RenderPrimitive;
    use fmn_render::RetainedFrameRendererError;
    use fmn_runtime::{FrameStreamError, PipelineError, PipelineStage};

    let (mut pipeline, emitter, received) = packet_pipeline();
    let mut stage = Stage::new();
    let mob = stage.add(shape().with_render_primitive(RenderPrimitive::DotCloud));
    stage.add_to_scene(mob).unwrap();
    // Old capture compiled on this thread and returned CameraRequired here.
    // The new path only admits the immutable state; the retained compiler's
    // original typed refusal is returned by the preparation worker at finish.
    pipeline.capture(&stage, 0).unwrap();
    let error = pipeline.finish().unwrap_err();
    let RenderError::Pipeline(FrameStreamError::Pipeline(failure)) = error else {
        panic!("lost original preparation failure: {error}");
    };
    assert!(matches!(
        failure.error,
        PipelineError::Stage {
            stage: PipelineStage::Prepare,
            source: NativeFrameError::Renderer(RetainedFrameRendererError::CameraRequired { .. }),
            ..
        }
    ));
    assert_eq!(failure.stats.outstanding_slots, 0);
    let output = emitter.finish().unwrap_err();
    assert_eq!(output.report.stats.outstanding, 0);
    assert!(received.lock().unwrap().is_empty());
}
