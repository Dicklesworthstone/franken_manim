//! Frozen source identity crosses the real live input and idle-clock boundary.
use super::*;
use fmn_studio::advance::{StudioAdvance, studio_advance_command};
use fmn_studio::protocol::{StudioInput, studio_input_command};

#[cfg(test)]
fn frame(worker: &mut LiveWorker) -> Vec<u8> {
    let WorkerResponse::Frame(FrameStream {
        payload: FramePayload::Pipe { bytes, .. },
        ..
    }) = worker
        .handle(SupervisorRequest::Scrub {
            scene: "Live".into(),
            frame: 1,
        })
        .unwrap()
    else {
        panic!("expected native PNG")
    };
    bytes
}

#[test]
fn portal_studio_replaced_camera_frame_keeps_controls_and_navigation_aligned() {
    crate::with_python_test_module("live replacement camera", |py, _module, globals| {
        let source = std::ffi::CString::new(
            r#"
import numpy as np
import manimlib as m
hits = []
def clicked(mob):
    hits.append(mob)
    mob.set_fill(m.GREEN)
s = m.Scene()
s._begin_studio_capture('Live', '11'*32, '22'*32, 96, 54, 8, 1, 0, 8, 1024*1024)
s.camera._core.set_pixel_shape(96, 54)
s.camera.fps = 8
previous_frame = s.frame
s.camera.init_frame(frame_shape=(64/9, 4), center_point=(3, 1, 0))
world = m.Square(side_length=.7, fill_color=m.RED, fill_opacity=1, stroke_width=0)
world.move_to((3, 1, 0))
fixed = m.Square(side_length=.7, fill_color=m.BLUE, fill_opacity=1, stroke_width=0)
fixed.shift(2*m.LEFT + m.UP).fix_in_frame()
s.add(m.Button(world, clicked), m.Button(fixed, clicked))
s.drag_to_pan = True
s.scroll_sensitivity = 1
s.wait_frames(2)
assert s.frame is previous_frame and s.camera.frame is not previous_frame
"#,
        )
        .unwrap();
        py.run(source.as_c_str(), Some(globals), Some(globals))
            .unwrap();
        let scene = globals
            .get_item("s")
            .unwrap()
            .unwrap()
            .cast_into::<PyScene>()
            .unwrap();
        let mut worker = LiveWorker::new(&scene).unwrap();
        assert_eq!(worker.frame_count().unwrap(), 2);
        let events = [
            EventPayload::MousePress {
                point: [0.0; 3],
                button: MouseButton::Left,
                modifiers: Modifiers::NONE,
            },
            EventPayload::MousePress {
                point: [-2.0, -1.0, 0.0],
                button: MouseButton::Left,
                modifiers: Modifiers::NONE,
            },
            EventPayload::MouseDrag {
                point: [0.0; 3],
                delta: [2.0, 0.0, 0.0],
                button: MouseButton::Left,
                modifiers: Modifiers::NONE,
            },
            EventPayload::MouseScroll {
                point: [0.0; 3],
                offset: [0.0, -9.0],
                modifiers: Modifiers::NONE,
            },
        ];
        let mut previous = frame(&mut worker);
        for (revision, event) in events.into_iter().enumerate() {
            let command = studio_input_command(
                "Live",
                &StudioInput {
                    frame: 1,
                    revision: revision as u64,
                    target: None,
                    event,
                },
            )
            .unwrap();
            worker
                .handle(SupervisorRequest::Play {
                    scene: "Live".into(),
                    command,
                })
                .unwrap();
            let current = frame(&mut worker);
            assert_ne!(
                previous, current,
                "input {revision} did not change the view"
            );
            previous = current;
        }
        py.run(
            c"assert hits == [world, fixed]\nassert s.frame is previous_frame\nnp.testing.assert_allclose(previous_frame.get_center(), (0, 0, 0), atol=1e-6)\nnp.testing.assert_allclose(s.camera.frame.get_center(), (2, 1, 0), atol=1e-6)\nassert abs(s.camera.frame.get_height() - 4*(1-9/54)) < 1e-6",
            Some(globals),
            Some(globals),
        )
        .unwrap();
        assert!(worker.failed.is_none());
        scene.call_method0("_abort_render").unwrap();
    });
}

#[test]
fn portal_studio_live_input_identity_preserves_the_last_good_frame() {
    for mode in ["before", "callback", "updater", "advance"] {
        crate::with_python_test_module("live input identity", |py, _module, globals| {
            let source = std::ffi::CString::new(
                r#"
import manimlib as m
valid, mode, events = True, 'idle', 0
def validate():
    if not valid:
        raise RuntimeError('declared project inputs changed')
class Live(m.Scene):
    def on_key_press(self, symbol, modifiers):
        global valid, events
        events += 1
        self.box.shift(m.RIGHT)
        if mode == 'callback':
            # Mutating this field cannot disable the worker's frozen owner.
            self.__dict__.pop('_fmn_studio_validate_inputs', None)
            valid = False
s = Live()
s._fmn_studio_validate_inputs = validate
s._begin_studio_capture('Live', '11'*32, '22'*32, 96, 54, 8, 1, 0, 8, 1024*1024)
s.camera._core.set_pixel_shape(96, 54)
s.camera.fps = 8
s.box = m.Square(fill_opacity=1)
def update(box, dt):
    global valid
    if (mode == 'updater' and dt == 0) or (mode == 'advance' and dt > 0):
        box.shift(m.UP)
        valid = False
s.box.add_updater(update)
s.add(s.box)
s.wait(0.25)
"#,
            )
            .unwrap();
            py.run(source.as_c_str(), Some(globals), Some(globals))
                .unwrap();
            let scene = globals
                .get_item("s")
                .unwrap()
                .unwrap()
                .cast_into::<PyScene>()
                .unwrap();
            let mut worker = LiveWorker::new(&scene).unwrap();
            let before = frame(&mut worker);
            globals.set_item("mode", mode).unwrap();
            if mode == "before" {
                globals.set_item("valid", false).unwrap();
            }
            let command = if mode == "advance" {
                studio_advance_command(
                    "Live",
                    StudioAdvance {
                        frame: 1,
                        revision: 0,
                        frames: 2,
                    },
                )
                .unwrap()
            } else {
                studio_input_command(
                    "Live",
                    &StudioInput {
                        frame: 1,
                        revision: 0,
                        target: None,
                        event: EventPayload::KeyPress {
                            key: Key::Character('a'),
                            modifiers: Modifiers::NONE,
                        },
                    },
                )
                .unwrap()
            };
            let error = worker
                .handle(SupervisorRequest::Play {
                    scene: "Live".into(),
                    command,
                })
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("declared project inputs changed"),
                "{mode}: {error}"
            );
            assert!(worker.failed.is_some(), "{mode}");
            assert_eq!(
                before,
                frame(&mut worker),
                "{mode} replaced the healthy capture"
            );
            if mode == "before" {
                assert_eq!(
                    globals
                        .get_item("events")
                        .unwrap()
                        .unwrap()
                        .extract::<u32>()
                        .unwrap(),
                    0
                );
            }
            scene.call_method0("_abort_render").unwrap();
        });
    }
}

#[test]
fn portal_studio_live_validator_refuses_noncallable_or_success_shaped_false() {
    crate::with_python_test_module("live validator contract", |py, _module, globals| {
        py.run(
            c"import manimlib as m; s=m.Scene(); s._fmn_studio_validate_inputs=False",
            Some(globals),
            Some(globals),
        )
        .unwrap();
        let scene = globals
            .get_item("s")
            .unwrap()
            .unwrap()
            .cast_into::<PyScene>()
            .unwrap();
        assert!(LiveWorker::new(&scene).is_err());
        let validator = py.eval(c"lambda: False", None, None).unwrap().unbind();
        assert!(validate_inputs(py, Some(&validator)).is_err());
        let valid = py.eval(c"lambda: None", None, None).unwrap().unbind();
        validate_inputs(py, Some(&valid)).unwrap();
    });
}

#[test]
fn portal_studio_stale_live_worker_leaves_replacement_input_usable() {
    for mode in [
        "stale",
        "validator",
        "callback",
        "updater",
        "advance-validator",
        "point-conversion",
        "handler-lookup",
    ] {
        crate::with_python_test_module("live capture ownership", |py, _module, globals| {
            let source = std::ffi::CString::new(
                r#"
import manimlib as m
import numpy as np
original_array = np.array
mode, armed, replacements, events = 'idle', False, 0, 0
def replace():
    global armed, replacement, replacements
    assert s.time == 0, 'replacement requires a pristine paused scene'
    armed = False
    s._abort_render()
    s._begin_studio_capture('Live', '33'*32, '44'*32, 96, 54, 8, 1, 0, 8, 1024*1024)
    s.camera._core.set_pixel_shape(96, 54)
    s.camera.fps = 8
    s.box = m.Square(fill_opacity=1).shift(m.RIGHT)
    s.add(s.box)
    s.wait(0.25)
    replacement = s._prepare_studio_live()
    replacements += 1
def validate():
    if armed and mode in ('validator', 'advance-validator'):
        replace()
def replacing_array(*args, **kwargs):
    if armed and mode == 'point-conversion':
        np.array = original_array
        replace()
    return original_array(*args, **kwargs)
class Live(m.Scene):
    def on_mouse_press(self, point, button, modifiers):
        global events
        events += 1
        if not armed:
            self.box.shift(m.UP)
    @property
    def on_key_press(self):
        if armed and mode == 'handler-lookup':
            replace()
        return self._key_press
    def _key_press(self, symbol, modifiers):
        global events
        events += 1
        if armed and mode == 'callback':
            replace()
        elif not armed:
            self.box.shift(m.UP)
s = Live()
s._fmn_studio_validate_inputs = validate
s._begin_studio_capture('Live', '11'*32, '22'*32, 96, 54, 8, 1, 0, 8, 1024*1024)
s.camera._core.set_pixel_shape(96, 54)
s.camera.fps = 8
def update(box, dt):
    if armed and mode == 'updater' and dt == 0:
        replace()
# Keep only the carried camera frame until replacement. A paused refresh
# captures without advancing the clock or violating pristine-scene admission.
s.frame.add_updater(update)
"#,
            )
            .unwrap();
            py.run(source.as_c_str(), Some(globals), Some(globals))
                .unwrap();
            let scene = globals
                .get_item("s")
                .unwrap()
                .unwrap()
                .cast_into::<PyScene>()
                .unwrap();
            let mut stale = LiveWorker::new(&scene).unwrap();
            assert_eq!(stale.frame_count().unwrap(), 1);
            globals.set_item("mode", mode).unwrap();
            globals.set_item("armed", true).unwrap();
            let input = |frame| {
                studio_input_command(
                    "Live",
                    &StudioInput {
                        frame,
                        revision: 0,
                        target: None,
                        event: if mode == "point-conversion" {
                            EventPayload::MousePress {
                                point: [0.0; 3],
                                button: MouseButton::Left,
                                modifiers: Modifiers::NONE,
                            }
                        } else {
                            EventPayload::KeyPress {
                                key: Key::Character('a'),
                                modifiers: Modifiers::NONE,
                            }
                        },
                    },
                )
                .unwrap()
            };
            if mode == "stale" {
                py.run(c"replace()", Some(globals), Some(globals)).unwrap();
            } else {
                let command = if mode == "advance-validator" {
                    studio_advance_command(
                        "Live",
                        StudioAdvance {
                            frame: 0,
                            revision: 0,
                            frames: 2,
                        },
                    )
                    .unwrap()
                } else {
                    input(0)
                };
                if mode == "point-conversion" {
                    py.run(c"np.array = replacing_array", Some(globals), Some(globals))
                        .unwrap();
                }
                let result = stale.handle(SupervisorRequest::Play {
                    scene: "Live".into(),
                    command,
                });
                py.run(c"np.array = original_array", Some(globals), Some(globals))
                    .unwrap();
                let error = result.unwrap_err();
                assert!(error.to_string().contains("ownership"), "{mode}: {error}");
                assert!(stale.failed.is_some(), "{mode}");
            }
            assert_eq!(
                globals
                    .get_item("replacements")
                    .unwrap()
                    .unwrap()
                    .extract::<u32>()
                    .unwrap(),
                1,
                "{mode} did not exercise replacement"
            );
            if matches!(
                mode,
                "validator" | "advance-validator" | "point-conversion" | "handler-lookup"
            ) {
                assert_eq!(
                    globals
                        .get_item("events")
                        .unwrap()
                        .unwrap()
                        .extract::<u32>()
                        .unwrap(),
                    0,
                    "{mode}: stale ownership was not rejected before event delivery"
                );
            }
            let error = stale.frame_count().unwrap_err();
            assert!(error.to_string().contains("ownership"), "{mode}: {error}");
            let error = stale
                .begin_session(
                    ProtocolDigest::from_hex(&"55".repeat(32)).unwrap(),
                    1024 * 1024,
                )
                .unwrap_err();
            assert!(error.to_string().contains("ownership"), "{mode}: {error}");
            let error = stale
                .handle(SupervisorRequest::Scrub {
                    scene: "Live".into(),
                    frame: 1,
                })
                .unwrap_err();
            assert!(error.to_string().contains("ownership"), "{mode}: {error}");

            let replacement = globals
                .get_item("replacement")
                .unwrap()
                .unwrap()
                .cast_into::<Recording>()
                .unwrap();
            let mut recording = replacement.borrow_mut();
            let Some(CapturedWorker::Live(worker)) = recording.worker.as_mut() else {
                panic!("expected the replacement live worker");
            };
            assert_eq!(worker.frame_count().unwrap(), 2);
            let before = frame(worker);
            worker
                .handle(SupervisorRequest::Play {
                    scene: "Live".into(),
                    command: input(1),
                })
                .unwrap();
            assert_ne!(before, frame(worker), "{mode} froze replacement input");
            assert!(worker.failed.is_none(), "{mode}");
            scene.call_method0("_abort_render").unwrap();
        });
    }
}
