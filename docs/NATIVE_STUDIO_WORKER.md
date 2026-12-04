# Executable native Studio workers

`fmn_studio::native` connects an owned native Scene to the existing isolated
worker protocol, retained CPU renderer, interactive editor and supervisor
recovery path. It does not serialize native closures or pretend that changing
a clock label executes them.

## Run the browser hosts

From a checkout with the repository's pinned Rust toolchain:

```sh
cargo run --locked -p fmn-studio --example native_live
cargo run --locked -p fmn-studio --example native_camera
```

Open the private loopback URL printed by the selected program. `native_live`
provides affine editing, selection, undo, inspection and overlays. The camera
example combines an animated lit surface, fixed-frame raster image, glow dot,
camera transition and subsequent camera updater. Both support timeline scrub
and worker restart. Press Enter in the launching terminal to stop the host
and reap its child.

The examples use `StdHostEntropy`, whose audited implementation currently
requires Unix; other hosts must provide an audited entropy capability rather
than a predictable fallback token. The parent runs the existing `Supervisor`,
`StdWorkerLauncher`, `FrameHub` and `StudioHost`. Only the disposable child
constructs or executes the scene. It is launched from the exact absolute
executable with a cleared, explicit environment and the bounded versioned pipe
protocol. Build digests are checked at handshake. Checkpoint caches are bounded
and process-local; the examples leave no cache files.

Restart relaunches the same already-built executable. These examples do not
invoke a compiler or implement incremental source rebuilding.

```sh
cargo run --locked -p fmn-studio --example native_live -- --self-test
cargo run --locked -p fmn-studio --example native_camera -- --self-test
```

These headless acceptance modes drive real child processes and authenticated
loopback HTTP. The live example deliberately panics a native callback and
checks supervisor survival, restart, editing/undo and PNG continuation. The
camera example checks camera/surface animation and recovery both during a
Transform and after a stateful camera updater has resumed. Neither example
requires CPython, system fonts or ffmpeg.

## Control the terminal preview

The standalone CLI accepts commands on stdin when `--tui` is selected. Run it
in a Kitty or sixel-capable terminal, including over SSH:

```sh
fmn studio --tui --no-browser @builtin circle_shift.v1
```

Type each command and press Enter. `play`, `pause` and `toggle` control playback;
`next` and `prev` move one frame; `step -1s` moves back one second; `seek 2.5s`
seeks to a time; and `first` / `last` reach the endpoints. Playback visits every
nominal frame and slows under rendering or terminal backpressure. Presenter
mode (`-p`) pauses at the same native segment boundaries as the browser.

`labels` lists authored FMTL labels and session bookmarks. `label NAME` jumps to
one, and `mark NAME` bookmarks the current frame for this terminal session.
`inspect` lists the current family graph; `inspect ID` shows an object's record
fields, bounds, uniforms and source span. Object IDs belong to that capture.
These preview operations do not edit the scene or append replay commands.

`help` prints the command list and `status` reports the acknowledged frame.
`quit`, or EOF after any queued commands, shuts down the host and reaps its
worker. Input is line-based; raw arrow and function keys are not bindings.
The same browser URL remains available while the terminal controls are active,
and browser seeks are reflected in the terminal. Narrated immutable recordings
retain their browser-only adapter.

## Build a native worker

Construct a fresh `Scene` and owned `Vec<NativeSegment>` in a factory.
`NativeSegment::Play` owns native animations plus `PlayOverrides`;
`NativeSegment::Wait` uses ordinary Scene wait semantics.
`NativeSceneProgram::from_interactive` also accepts an existing editor without
registering duplicate input listeners.

A program requires frame zero, play count zero, and no skip/range or presenter
mode. It steps through Proscenium's existing begin/prepare/complete/finish
operations. Segment finalization happens when execution moves beyond its last
capture, not prematurely while paused on that capture. Updater suspension,
animation cleanup, empty plays and zero-duration waits keep their native
semantics. Every capture is checked against the actual rational Scene clock.

Index zero is the constructed state. Later indices are actual Scene captures.
The program `frame_limit` is the highest admitted capture; the worker's
`frame_count` is that limit plus one. Durations use the existing rational-clock
quantization: do not assume that decimal `0.1` always means exactly three
samples at 30 fps.

Construct `NativeWorkerConfig` with the scene name, executable digest,
source/input closure digest, frame count, fps and retained renderer policy.
Pass it and the factory to `NativeSceneWorker::new`, then pass the worker to
`serve_worker` inside the disposable child. Use the same `ProtocolLimits` for
the service and pipe driver. The examples are complete host compositions.

The worker keeps one live cursor, not a prerendered movie. Clean forward scrubs
continue the same callback owner. Backward scrubs reconstruct from a new factory
and execute to the target. Native Scene/animation/editor snapshots retain their
ordinary memory costs; only one capture packet is held during stepping.

## Present a native scene

The standalone Studio accepts presenter mode for its executable native scenes:

```sh
fmn studio -p @builtin circle_shift.v1
```

The browser starts paused at the constructed frame. Choose **Continue**, press
Space or Enter with the preview focused, or click the preview to play through
the next native `play` or `wait` segment. Playback pauses on that segment's last
nominal capture. Key repeat does not consume another pause. The scene clock,
updaters, animation cleanup and deferred constructors stay paused until playback
continues; waiting for the presenter adds no frames to the authored timeline.
Zero-duration segments produce no extra presentation frame.

Scrubbing and inspection remain available while paused. With **Send preview
input to the scene** enabled, preview clicks and keys edit the scene; the
**Continue** button still controls presentation. At the final capture the
transport shows **Finished**; use the timeline to revisit an earlier segment.

Custom native hosts opt in with `worker_config.presenter_mode = true`. Keep
the underlying `Scene`'s `RuntimeConfig.presenter_mode` false: Studio holds
between worker requests, while a blocking runtime hold would prevent that
worker from receiving input. The worker exposes `presenter.enabled` and
`presenter.at_boundary` in inspection, and binds this policy into its recovery
input closure. The shipped browser uses those native boundary observations;
it does not infer segment duration from elapsed wall time.

Offline rendering and recorded FMTL playback still reject `-p`: they have no
interactive authored segment controller. The standalone offline diagnostic
names `fmn studio` as the interactive alternative.

## Mixed camera rendering

The default `camera: None` keeps affine vector rendering. Select a base camera
for mixed vectors, UV-grid surfaces, triangle meshes, image quads and dot clouds:

```rust
worker_config.renderer.engine = fmn_render::EngineIdentity::certified();
let viewport = worker_config.renderer.frame.viewport;
worker_config.camera = Some(fmn_render::CameraConfig {
    resolution: (viewport.width, viewport.height),
    fps: worker_config.fps,
    background: worker_config.renderer.frame.background,
    ..fmn_render::CameraConfig::default()
});
```

This selects Lumen's existing retained camera CPU renderer. Projection,
clipping, painter order, depth, lighting, texture sampling, fixed-frame content
and glow remain its responsibility. Viewport, background and fps must agree
with worker policy. Fast-CPU/annex identities refuse on this route rather than
mislabeling the executed engine. Selecting the certified engine does not itself
claim a completed cross-platform release certification matrix.

Without a camera rig, this configuration stays fixed throughout playback.
With a rig, its output policy stays fixed while native state drives the pose.

## Animated cameras on the same Scene clock

`fmn_scene::CameraRig` creates a point-free family of twelve ordinary native
scalar trackers: center xyz, width, quaternion xyzw, vertical field of view,
and light xyz. Native animations and updaters mutate those channels. They are
part of the existing Stage snapshots and SceneState bytes, not a parallel
camera clock or renderer callback.

```rust
use fmn_scene::{CameraRig, PlayOverrides};
use fmn_studio::native::{NativeSceneProgram, NativeSegment};

// `scene` and `base_camera` are the native scene and validated capture config.
let rig = CameraRig::new(&mut scene, &base_camera)?;
let mut destination = base_camera.clone();
destination.frame.set_center([1.0, 0.0, 0.2])?;
destination.frame.set_width(10.0)?;
destination.frame.set_euler_angles(Some(0.6), Some(0.9), Some(0.0))?;
destination.light_source_position = [4.0, 6.0, 10.0];

let movement = rig.animate_to(&mut scene, &destination)?;
let program = NativeSceneProgram::new(
    scene,
    vec![NativeSegment::Play {
        animations: vec![Box::new(movement)],
        overrides: PlayOverrides { run_time: Some(2.0), ..PlayOverrides::default() },
    }],
    60, // 2 seconds at 30 fps; worker frame_count is 61
)?.with_camera_rig(rig)?;
```

`animate_to` returns the existing Choreo `Transform`: normal easing, timing,
composition and suspension apply. Its detached target has no inherited
updaters, so source callbacks cannot move the requested destination. Resolution,
background, samples and other output policy are not animated by this helper.
The quaternion target is chosen in the source hemisphere, avoiding the zero
midpoint between equivalent q and -q orientations. Interpolation is normalized
linear interpolation, not spherical interpolation or constant angular speed.

The existing native Transform default keeps source updaters active. Thus a
source updater can still change the visible pose after interpolation, while
the detached target stays fixed. To pause source camera updaters during the
transition, explicitly set the returned animation's configuration before play:

```rust
use fmn_anim::Animation;
let mut movement = rig.animate_to(&mut scene, &destination)?;
movement.state_mut().config.suspend_mobject_updating = true;
```

The runnable camera example uses this explicit mode. Normal animation finish
resumes the source updaters; starting-copy updater behavior is unchanged.

For independent channels, `center()`, `width()`, `orientation()`,
`field_of_view()` and `light()` return the original tracker handles. Attach
ordinary native dt-updaters or use them as native Transform targets. Raw
quaternion-channel authors must choose consistent signs themselves. Near-pole
initial orientations are retained without extracting and rounding Euler angles.

Bind the rig once before execution. A foreign, removed or structurally changed
rig refuses; invalid width/FOV, non-finite values and zero quaternions cannot
produce successful capture or checkpoint receipts. Sampling reads the captured
state without running callbacks or altering it. A rig requires an explicit
worker CameraConfig. Frame height follows that output aspect ratio.

The renderer keeps a monotone camera revision when pose or light changes;
newly constructed camera revision counters cannot accidentally reuse stale
projection caches. Inspector scale is sampled from the current rig even when
a fresh renderer has not drawn yet. Camera inspection still advertises
`input_events: false`: perspective-aware editing and projected diagnostic
overlays remain unavailable and refuse before changing the scene.

## Input, journals and recovery

On the affine route, `Event` dispatches to existing native listeners at the
paused frame, then renders a new PNG. Inspection and overlays share the edited
arena. Input does not tick updaters or advance time. These edits are transient:
the next seek reconstructs from source; they are not reported as durable edits.

`Play` accepts canonical `studio_seek_command` identities. It executes from a
fresh factory and journals real `Scene::state_bytes()`: actual clock, RNG, play
count, geometry and camera tracker state. Entries carry the source/input
closure, worker build and capture contract. Camera scenes additionally bind
normalized base capture policy; rigged scenes bind the rig schema and its
initial root position. A different factory rig selection refuses before
playback. No process-local arena address enters the binding identity.

Renderer records describe the stable base policy and rig binding. Animated
poses are native SceneState, not an ever-growing list of renderer identities.
Changes to base projection/light/output policy invalidate journal reuse.
Use the supervisor's read-validation path for checkpoints: static policy and
role-binding authority live in the journal, not in bare SceneState bytes.

Replay is disabled by default: unknown callback programs are opaque barriers.
Both replay policies require a deterministic factory: each invocation creates
independent captures and depends only on the hashed source/input closure.
Unjournaled I/O and externally shared mutable state must not affect execution.
The policy selects how that factory recovers an interrupted program:

| `NativeReplayPolicy` | Recovery behavior |
| --- | --- |
| `Disabled` | Callback recovery and durable input refuse. |
| `ColdVerified` | Reconstruct from frame zero, then compare complete state bytes before installing the replacement owner. |
| `Checkpointed` | Restore admitted waits directly, including final waits after completed animation/construction; use verified cold reconstruction for other captures. |

### Restore registered wait programs

`Checkpointed` can restore a schedule consisting entirely of `Wait` and
`WaitFrames` segments, including zero-duration waits. It also restores captures
inside the original trailing wait suffix of a mixed schedule, after all earlier
`Play` and deferred `Build` steps have finished. For example, a program with
`play_with(...)` followed by `WaitFrames { frames: 870 }` can restore directly
during that final hold: its completed animation, generated objects and RNG state
come from the snapshot, and its earlier callbacks are not executed again.

Updaters must be registered
through a fresh `NativeUpdaterRegistry` in each factory. Its registration
methods accept function pointers, and all mutable callback state must live in
durable Stage records or trackers. Registration does not run an initial update.
Change the supplied version digest whenever a function's behavior changes.

For example, after constructing `scene` and rooting `mob`:

```rust
use fmn_scene::studio_bridge::{Mob, Stage};
use fmn_studio::native::{
    NativeReplayPolicy, NativeSceneProgram, NativeSegment, NativeUpdaterRegistry,
};
use fmn_studio::protocol_digest;

fn drift(stage: &mut Stage, mob: Mob, dt: f64) {
    stage.shift(mob, [0.05 * dt, 0.0, 0.0]);
}

let mut registry = NativeUpdaterRegistry::new();
registry.register_dt(scene.stage_mut(), mob, protocol_digest(b"drift-v1"), drift)?;
let program = NativeSceneProgram::new(
    scene,
    vec![NativeSegment::WaitFrames { frames: 900 }],
    900,
)?
.with_checkpoint_registry(registry)?;
worker_config.replay = NativeReplayPolicy::Checkpointed;
```

`register_no_dt` supports ordinary scene updaters with signature
`fn(&mut Stage, Mob)`. Unregistered callbacks, replaced bindings and native
`updater_state` attributes require cold reconstruction. Waits in a fully declared
schedule of supported native plays and waits can resume before later plays;
the closed-schedule contract is described below. Schedules with deferred work
retain the original final-wait-suffix path. A terminal closed native `Play` can
also restore its prepared lifecycle. A generated wait inside deferred work does
not become an independent durable continuation.

Custom preflight hooks, sound requests, input history, live event ingress and
edited source spans cannot be discarded by a direct restore. Deferred access
to `NativeBuildContext::spans_mut` or `event_dispatcher_mut` requires cold
reconstruction because the fresh factory has not installed those bindings.
Dormant listeners installed by the initial factory remain eligible for complete
all-wait schedules when no input has run. Mixed schedules require the default
editor listeners only: an author listener could share mutable captures with an
earlier animation or build, even without changing its registration. Existing
native-attribute, padding-link and rollback-identity refusals also apply after
completed animation.

An admitted checkpoint uses the versioned `FMNR` envelope. It binds the original
root RNG seed separately from the serial RNG stream, the source/input closure,
worker build, frame grid, initial factory state, declared schedule and updater
versions. It carries the durable scene data, current Stage alignment frame,
cumulative effect evidence and exact open-wait cursor. Restoration validates
these identities on an independent factory instance, installs the data and
rebinds the registered functions under their original updater identities.
It does not evaluate the preceding frames, rerun the current wait's zero-dt
opener, or emit its pre-play lifecycle again.

The original all-wait envelope remains readable and keeps its canonical bytes.
Waits after a completed executable prefix use a separate `FMNR` record that also
binds the wait's suffix index and the completed prefix's frame, segment and play
counters. These counts remain distinct: deferred constructors and empty plays can consume schedule
entries without incrementing the scene's play count. No executable prefix is
decoded or resumed, and its stateful effect evidence remains in the journal.

The next sample retains its original segment alpha, global frame index and
frame-indexed RNG. A checkpoint on the wait's last capture still has a pending
epilogue; moving forward finishes it once before opening the next segment.
Forward journal suffixes continue from the restored cursor and charge only the
new frame work. Every requested state hash is still checked before the candidate
is installed. A later divergence installs no earlier prefix.

Static wait continuations also recover the proof used by
`Scene::try_advance_pure_wait`. One call can advance across unobserved remaining
samples in time independent of their count, while keeping the original global
clock, alpha grid and pending epilogue. The proof belongs to the current scene
owner and rechecks updater, input and live-view activity before advancing.
It does not require inventing a historical begin snapshot; when current effects
prevent the jump, normal per-frame stepping remains available.

### Prepared native plays

A terminal `NativeSegment::Play` followed only by its original declarative
wait suffix can resume supported native animations without replaying its
prefix or rerunning `begin()`. The closed carriers include `Transform`,
`Rotating`, `VFade`, `ShowPartial`, `DrawBorderThenFill` (including `Write`),
`ShowIncreasingSubsets`, `ShowSubmobjectsOneByOne`, `WiggleOutThenIn`, and
`VShowPassingFlash` (including `FlashAround`), plus eager `AnimationGroup` and
`LaggedStart` compositions of supported carriers. Native word and letter reveals
that use the subset carriers share this recovery path.
The continuation preserves the prepared copies, family alignment, timing,
rate function and updater-suspension state. Drawing animations also retain
their outline and each family member's draw/fill phase, so a reversing rate
curve resumes the same visible frame and subsequent transitions. Subset reveals
retain their complete original child inventory even when those children are
temporarily hidden. Stroke flashes retain their begin-time tapered width
profiles, and wiggles retain their explicit scale and rotation pivots.

The animation continuation format (`FMPC`) uses additive minor version 3 for
these carriers. Earlier supported documents remain readable, and their carrier
payload layouts are unchanged. Restoring a continuation does not rerun `begin()`
or allocate new stage mobjects.

Live `MoveAlongPath::new(moving, path)` also supports durable serial recovery,
including inside eager `AnimationGroup` and `LaggedStart` compositions. Its
`FMPC` minor-8 carrier binds the original live path handle and generation; the
saved scene retains the moving family's current incremental pose. Restoring
does not rerun `begin()` or freeze the path into an immutable curve. Later
geometry changes and concurrent path animations remain visible, and a removed
or malformed path still refuses its next sample before time or capture advances.
The path-query cache is rebuilt on demand after restoration.

This continuation remains serial and unclassified for independent frame work.
It does not admit callback rates, path or scene updaters, or live record views.
An active `Succession` containing live path motion keeps its existing cold
reconstruction fallback because incremental motion has no rewindable family
history. Captured absolute-pose path motion retains its original carrier and
version, as do all previously supported continuation documents.

The saved cursor can sit on the last nominal capture with `finish()` and
cleanup still pending. Restoration performs that epilogue exactly once when
playback advances. Identity validation binds the native declaration and
parameters to the fresh factory before installing the continuation. Nested
groups preserve their original layout lag, duration scaling and exact child
intervals, including fractional frame boundaries. Restoring a group does not
begin its children or allocate new mobjects. Unknown animation wrappers,
callback rates and stateful `Succession` retain bounded cold reconstruction;
interpolation purity alone does not establish that their lifecycle hooks are
serializable.

### Closed native schedules

Recovery also works during earlier plays and intermediate waits when the factory
declares the entire native schedule up front. For example, a `Write`, a wait,
a nested `AnimationGroup`, and another wait can resume during the first drawing
or the intervening wait. The active play must satisfy the same closed, pure
continuation contract as a terminal play.

This path requires every original segment to be a supported native `Play`,
`Wait`, or `WaitFrames`, with no deferred `Build`. Animation carriers must still
be fresh when the factory returns: no prior timing preparation, begin state,
starting copies, family tables, or pending lifecycle state. The worker binds
every original declaration and its exact planned frame count to the saved
program cursor. Unsupported future animations, callback rates, and already
prepared carriers retain the verified cold path.

Restoration installs the SceneState in an independent factory's arena, verifies
every future declaration and handle against that restored state, and discards
only the already-started factory segments. The active segment resumes from its
saved frame. Future animations stay unopened until playback reaches them, after
the current segment's pending finish and cleanup. Zero-frame waits still consume
their original segment and play counts exactly once.

The additional `FMNR` record binds the full schedule digest, active segment kind,
base frame, completed samples and play count. Existing all-wait, wait-tail and
terminal-play checkpoints retain their original canonical encoding, including
when they are restored and captured again.

### Recovery example and receipts

Run the portable registered-updater example:

```sh
cargo run --locked -p fmn-studio --example native_checkpoint
```

It performs a one-second deferred native rotation, enters a 29-second wait with
a registered updater, commits frame 600, and restores it in an independent worker whose frame-work
budget is only **one frame**, and verifies that frame 601's encoded PNG equals
the uninterrupted worker's PNG. Replaying the prefix could not fit that budget.
The example uses the real worker service and renderer in-process and prints the
restored frame, checkpoint size and PNG digest; it needs no browser, GPU, Python
or ffmpeg.

`NativeSceneWorker::last_restore()` reports `NativeRestoreMode::Checkpoint` or
`ColdVerified`, the restored frame and any fallback reason. Inspector JSON
exposes the same evidence in `native_restore`; the `mode` strings are
`checkpoint` and `cold_verified`. Legacy SceneState checkpoints retain verified
cold reconstruction. Checkpoints for opaque schedules and committed input
retain their existing format and named fallback, so opting into `Checkpointed`
does not claim those callbacks are serializable or frame-parallel pure.

Replay validates ranges, source/effect/backend identities, event ownership,
checkpoint hashes and total frame-work budgets. Only executed entries replace
the crash tail; empty replay preserves the owner and tail.

A failed live execution invalidates that cursor rather than pretending record
restoration rolls back closure state. A new seek can construct a healthy owner.
Complete encoded responses are budget-checked before committed state is exposed.
Other limits cover frames, replay work, viewport pixels, checkpoints and JSON.
The supervisor's process deadline remains the boundary for non-returning native
callbacks; an in-process frame counter cannot interrupt arbitrary native code.

## Scope and validation

This is the explicit native-factory front door. The default CLI captured-
artifact worker is unchanged, and these examples do not discover or compile
arbitrary source files. Programs have an owned declarative segment schedule,
not a suspended arbitrary Rust stack. Perspective editing, projected overlays,
Metal presentation, Python callback ownership and audio export are not added.

Admitted waits, terminal native plays, and earlier segments of closed native
schedules restore data and their continuation without prefix execution. Other
schedules still need bounded cold execution.
Restore latency and memory
cost depend on the saved scene; no constant-time claim is made. Native editing
history does not rewind external state inside closures.

The focused Native Studio workflow runs the whole Studio test suite, native
editing history, and both real-child/HTTP self-tests. Camera-motion tests compare
every PNG against ordinary Scene playback at 8 and 30 fps, check fixed-frame
invariance and 1/4/16-thread equality, repeated reads, invalid input, binding
changes and camera-callback recovery. Transition tests cover opposite-quaternion
signs, updater-free targets under both suspension modes, and pre-allocation
refusal. These tests supplement, not replace, mandatory workspace governance,
formatting, lint and certification. A focused execution pass is not a
full-workspace gate pass.
