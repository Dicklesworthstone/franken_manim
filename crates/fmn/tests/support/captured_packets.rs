//! Shared real-render witness for delayed scene/camera packet submission.

use std::fmt::Display;
use std::sync::{Arc, Mutex};

use fmn::rendering::{NativeFramePipeline, RenderError};
use fmn_anim::{FramePacket, RationalFrameClock};
use fmn_core::color::LinearRgba;
use fmn_core::rng::RngRoot;
use fmn_frame::convert::rgba16f_to_rgba8;
use fmn_frame::{FrameBuffer, FrameLayout, PixelFormat};
use fmn_mobject::{Mobject, RecordBuffer, RecordSchema, Stage};
use fmn_output::{EmitterConfig, OrderedEmitter, SinkBinding, SinkWrite};
use fmn_platform::topology::HardwareTopology;
use fmn_render::{
    Camera, CameraConfig, EngineIdentity, FrameConfig, RetainedFrameRenderer,
    RetainedFrameRendererConfig, ScreenMap, Tiling, Viewport,
};
use fmn_runtime::{ExecutionPlan, OutputPixelFormat, PlanRequest, RenderIntent, SurfaceSpec};

type Pixels = Vec<(u64, Vec<u8>)>;
type CapturedFrames = Arc<Mutex<Pixels>>;

fn message(error: impl Display) -> String {
    error.to_string()
}

fn plan(threads: u32, window: usize) -> Result<ExecutionPlan, String> {
    ExecutionPlan::derive(
        PlanRequest::certified(
            RenderIntent::Offline,
            SurfaceSpec::lumen(32, 24),
            OutputPixelFormat::Rgba8,
        )
        .with_max_cpu_threads(threads as usize)
        .with_max_frames_in_flight(window),
        &HardwareTopology::from_group_sizes(&[threads]).map_err(message)?,
        None,
    )
    .map_err(message)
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

fn pipeline(
    plan: ExecutionPlan,
    config: RetainedFrameRendererConfig,
    camera: Option<Camera>,
) -> Result<(NativeFramePipeline, OrderedEmitter, CapturedFrames), String> {
    let received = Arc::new(Mutex::new(Vec::new()));
    let output = Arc::clone(&received);
    let emitter = OrderedEmitter::new(
        EmitterConfig::new(
            FrameLayout::tight(PixelFormat::Rgba8, 32, 24).map_err(message)?,
            plan.frames_in_flight,
            0,
        )
        .map_err(message)?,
        vec![SinkBinding::reliable(
            "captured-packet-witness",
            move |sequence, frame: &FrameBuffer| {
                output
                    .lock()
                    .expect("capture sink lock")
                    .push((sequence, frame.as_bytes().to_vec()));
                Ok(SinkWrite::Consumed)
            },
        )],
    )
    .map_err(message)?;
    let pipeline =
        NativeFramePipeline::new(plan, config, camera, emitter.handle()).map_err(message)?;
    Ok((pipeline, emitter, received))
}

fn camera_pixels(
    serial: &mut RetainedFrameRenderer,
    stage: &Stage,
    camera: &Camera,
) -> Result<Vec<u8>, String> {
    serial.render_with_camera(stage, camera).map_err(message)?;
    let mut output =
        FrameBuffer::new(FrameLayout::tight(PixelFormat::Rgba8, 32, 24).map_err(message)?);
    rgba16f_to_rgba8(serial.frame(), &mut output).map_err(message)?;
    Ok(output.as_bytes().to_vec())
}

fn delayed_camera_frames(threads: u32, window: usize) -> Result<Pixels, String> {
    let plan = plan(threads, window)?;
    let config = config(&plan);
    let mut camera_config = CameraConfig {
        resolution: (32, 24),
        fps: 10,
        background: config.frame.background,
        ..CameraConfig::default()
    };
    camera_config
        .frame
        .set_shape([16.0 / 3.0, 4.0])
        .map_err(message)?;
    camera_config
        .frame
        .set_euler_angles(Some(0.4), Some(0.7), None)
        .map_err(message)?;
    camera_config.light_source_position = [-8.0, 5.0, 10.0];
    let first_camera = Camera::new(camera_config.clone()).map_err(message)?;
    let (mut pipeline, emitter, received) = pipeline(plan, config, Some(first_camera.clone()))?;
    let mut serial = RetainedFrameRenderer::new(config).map_err(message)?;
    let mut stage = Stage::new();
    let mob = stage.add(fmn_library::Cube::new(1.4).into());
    stage.add_to_scene(mob).map_err(message)?;
    let mut clock = RationalFrameClock::new(10).map_err(message)?;
    let rng = RngRoot::from_seed(7);
    let mut camera = first_camera.clone();
    let mut packets = Vec::new();
    let mut journal = Vec::new();
    let mut expected = Vec::new();
    for sequence in 0..6_u64 {
        clock.advance_frames(1).map_err(message)?;
        let packet = FramePacket::freeze_barrier(&stage, &clock, &rng);
        expected.push((
            sequence,
            camera_pixels(&mut serial, &packet.materialize_stage(), &camera)?,
        ));
        journal.push(packet.clone());
        let packet = pipeline.freeze_packet(packet);
        if packet.metadata().frame_index() != sequence as i64 + 1 {
            return Err("captured packet lost its exact frame metadata".to_owned());
        }
        packets.push(packet);

        // None of these frames has been submitted yet. Both the arena and
        // camera advance beyond every retained capture before admission.
        stage.shift(mob, [0.15, 0.05, 0.0]);
        camera_config
            .frame
            .set_center([0.25 * (sequence + 1) as f64, 0.0, 0.0])
            .map_err(message)?;
        camera_config.light_source_position = if sequence % 2 == 0 {
            [8.0, -5.0, -10.0]
        } else {
            [-8.0, 5.0, 10.0]
        };
        pipeline
            .update_camera(camera_config.clone())
            .map_err(message)?;
        camera = Camera::new(camera_config.clone()).map_err(message)?;
    }

    // Independent witnesses ensure an unlit or symmetric fixture cannot hide
    // a mutation that retains only geometry, only pose, or only lighting.
    let first_stage = journal[0].materialize_stage();
    let mut wrong_pose = first_camera.clone();
    wrong_pose
        .frame_mut()
        .set_center([2.0, 0.0, 0.0])
        .map_err(message)?;
    if camera_pixels(&mut serial, &first_stage, &wrong_pose)? == expected[0].1 {
        return Err("camera fixture did not distinguish captured poses".to_owned());
    }
    let mut wrong_light = first_camera.clone();
    wrong_light
        .set_light_source_position([8.0, -5.0, -10.0])
        .map_err(message)?;
    if camera_pixels(&mut serial, &first_stage, &wrong_light)? == expected[0].1 {
        return Err("camera fixture did not distinguish captured light positions".to_owned());
    }
    if camera_pixels(&mut serial, &stage, &first_camera)? == expected[0].1 {
        return Err(
            "camera fixture did not distinguish frozen geometry from later edits".to_owned(),
        );
    }
    drop(stage);

    for (sequence, packet) in packets.into_iter().enumerate() {
        pipeline
            .capture_packet(packet, sequence as u64)
            .map_err(message)?;
    }
    let stats = pipeline.finish().map_err(message)?;
    emitter.finish().map_err(message)?;
    if stats.emitted != 6 || stats.outstanding_slots != 0 || stats.max_in_flight > window {
        return Err(format!(
            "delayed packet pipeline did not drain within its window: {stats:?}"
        ));
    }
    let actual = received.lock().map_err(message)?;
    if *actual != expected {
        return Err(format!(
            "delayed scene/camera/light captures changed at {threads} threads and window {window}"
        ));
    }
    Ok(expected)
}

fn foreign_packet_retry() -> Result<usize, String> {
    let plan = plan(1, 1)?;
    let config = config(&plan);
    let (mut source, source_emitter, source_frames) = pipeline(plan.clone(), config, None)?;
    let (mut destination, destination_emitter, destination_frames) = pipeline(plan, config, None)?;
    let mut stage = Stage::new();
    let mut records = RecordBuffer::new(RecordSchema::vmobject(), 3).map_err(message)?;
    records.write_range(
        "point",
        0,
        &[-1.5, -1.0, 0.0, 0.0, 1.25, 0.0, 1.5, -1.0, 0.0],
    );
    records.write_range("fill_rgba", 0, &[0.2, 0.6, 1.0, 1.0].repeat(3));
    let mob = stage.add(Mobject::from_buffer(records));
    stage.add_to_scene(mob).map_err(message)?;
    let clock = RationalFrameClock::new(30).map_err(message)?;
    let packet = FramePacket::freeze_barrier(&stage, &clock, &RngRoot::from_seed(7));
    let source_packet = source.freeze_packet(packet.clone());
    if !matches!(
        destination.capture_packet(source_packet.clone(), 0),
        Err(RenderError::InvalidOptions(
            "captured packet belongs to a different frame pipeline"
        ))
    ) {
        return Err("a pipeline accepted another pipeline's captured packet".to_owned());
    }
    let stats = destination.flush().map_err(message)?;
    if (stats.submitted, stats.emitted, stats.outstanding_slots) != (0, 0, 0)
        || destination_emitter.stats().outstanding != 0
    {
        return Err("foreign packet refusal consumed output capacity or a sequence".to_owned());
    }

    // Sequence zero remains available. Cloning for the failed destination
    // does not invalidate the original source pipeline's captured packet.
    let destination_packet = destination.freeze_packet(packet);
    destination
        .capture_packet(destination_packet, 0)
        .map_err(message)?;
    source.capture_packet(source_packet, 0).map_err(message)?;
    let destination_stats = destination.finish().map_err(message)?;
    let source_stats = source.finish().map_err(message)?;
    destination_emitter.finish().map_err(message)?;
    source_emitter.finish().map_err(message)?;
    if destination_stats.emitted != 1
        || source_stats.emitted != 1
        || *destination_frames.lock().map_err(message)? != *source_frames.lock().map_err(message)?
    {
        return Err("a valid capture failed after foreign packet refusal".to_owned());
    }
    Ok(2)
}

/// Verify real certified pixels after delayed capture and origin refusal.
/// Returns the number of checked output frames for the e2e evidence log.
pub fn verify_captured_packets() -> Result<usize, String> {
    let mut one_thread_pixels = None;
    let mut checked = 0;
    for threads in [1, 4] {
        for window in [1, 3] {
            let pixels = delayed_camera_frames(threads, window)?;
            checked += pixels.len();
            if let Some(previous) = &one_thread_pixels {
                if previous != &pixels {
                    return Err("worker schedules changed captured camera pixels".to_owned());
                }
            } else {
                one_thread_pixels = Some(pixels);
            }
        }
    }
    Ok(checked + foreign_packet_retry()?)
}
