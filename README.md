<p align="center">
  <img src="franken_manim_illustration.webp" alt="franken_manim - A sovereign, deterministic rewrite of manim in pure Rust" width="800">
</p>

# franken_manim

<div align="center">

[![License: MIT + Rider](https://img.shields.io/badge/License-MIT_+_OpenAI/Anthropic_Rider-blue.svg)](./LICENSE)
[![Rust Edition](https://img.shields.io/badge/Rust-2024_Edition-orange.svg)](https://doc.rust-lang.org/edition-guide/rust-2024/)
[![toolchain: pinned nightly](https://img.shields.io/badge/toolchain-pinned_nightly-purple.svg)](./docs/planning/COMPREHENSIVE_PLAN_FOR_THE_DESIGN_OF_FRANKEN_MANIM.md)
[![unsafe: forbidden*](https://img.shields.io/badge/unsafe-forbidden*-success.svg)](https://github.com/rust-secure-code/safety-dance/)
[![external tools: ffmpeg, only](https://img.shields.io/badge/external_tools-ffmpeg,_only-black.svg)](./docs/planning/COMPREHENSIVE_PLAN_FOR_THE_DESIGN_OF_FRANKEN_MANIM.md)
[![LaTeX: none, anywhere](https://img.shields.io/badge/LaTeX-none,_anywhere-teal.svg)](./docs/planning/COMPREHENSIVE_PLAN_FOR_THE_DESIGN_OF_FRANKEN_MANIM.md)
[![Parity Ledger coverage](./docs/api/parity_coverage.svg)](./docs/api/schema.md)

**A sovereign, deterministic rewrite of manim (Grant Sanderson's mathematical-animation engine behind 3Blue1Brown) in pure Rust on the FrankenSuite. API- and semantics-compatible with `manimlib`, it typesets TeX mathematics natively (no LaTeX, no Pango, no system fonts), rasterizes Bézier geometry analytically instead of replaying GPU workarounds, and produces bit-identical certified renders on any machine at any thread count. The native Rust library, `fmn` CLI, and Studio install as one CPython-free binary that needs nothing but (optionally) ffmpeg; existing Python scenes use the separately installed, host-CPython `fmn-python` portal.**

</div>

```bash
curl -fsSL https://raw.githubusercontent.com/Dicklesworthstone/franken_manim/main/scripts/install.sh | bash
```

> **A note on tense (read this first).** This README is written in the **present tense, as if the entire design in [`COMPREHENSIVE_PLAN_FOR_THE_DESIGN_OF_FRANKEN_MANIM.md`](./docs/planning/COMPREHENSIVE_PLAN_FOR_THE_DESIGN_OF_FRANKEN_MANIM.md) is fully realized**: the 1.0 target state where every performance gate is green and every subsystem is live. This is a deliberate choice. It lets the document describe the *finished* system so it gets **trued-up in place as milestones land** (§20's gates G0→G5) rather than rewritten from scratch later. Where the plan itself tiers something out as genuinely future work (complex-script shaping, CFF fonts, arbitrary GLSL, all covered under [Limitations](#limitations)), the README says so plainly. Everything else below is the spec of the system this repository builds.

---

## TL;DR

**The problem.** manim's *ideas* are superb and its *substrate* is an accident of history. The engine behind 3Blue1Brown is ~23,000 lines of Python riding roughly thirty third-party packages, an OpenGL driver stack, a C Pango build, **a full LaTeX distribution**, and CPython. The LaTeX dependency alone means no clean install, no WASM, no server deployment without a container full of native software, and no reproducibility: two machines rendering the same scene routinely produce different output. And under the beloved API, the mathematics is approximate: `get_arc_length` returns a chord-length heuristic, `MoveAlongPath` doesn't move at constant speed, three mutually inconsistent arc-density conventions coexist, the frame clock accumulates float drift, and strokes are ≤32-segment polyline ribbons pretending to be curves.

**The solution.** `franken_manim` keeps what made manim great (the class surface, the scene model, the animation semantics, the *look*) and rebuilds the substrate from scratch in Rust. The FrankenSuite already replaced the scientific stack (`franken_numpy`, `frankenscipy`, `franken_networkx`, `frankenpandas`, `frankentorch`, `asupersync`); the missing piece was mathematics on screen, so this program builds **fmd-math**: a clean-room TeX-math layout engine (KaTeX/Typst-class) that lands inside `franken_markdown` with Computer Modern bundled, giving every Franken document native `$…$` math and deleting LaTeX from the animation pipeline entirely. Under manim's familiar names, everything now does the correct thing: true arc length, one drift-free rational clock, one seeded RNG, defined color science, analytic curve rasterization. The Reference (`3b1b/manim`, commit-pinned) is the design oracle and the aesthetic bar, **not a pixel warden**.

**Why `franken_manim`:**

| | `franken_manim` |
|---|---|
| Installation | **One native binary.** No LaTeX, dvisvgm, Pango, fontconfig, system fonts, or Python is required for the Rust API, `fmn`, or Studio. ffmpeg is the *single* external tool, and even it is optional (native y4m/PNG/GIF outputs). Existing Python scenes use the optional wheel and a supported host CPython. |
| Typesetting | Native TeX-math layout (**fmd-math**) on bundled Computer Modern, laid out by TeX's published rules; text shaping on bundled OFL faces. Substring→glyph **span maps come from layout provenance**; manim's render-twice-and-align hack is dead. |
| Correctness | True arc length, constant-speed paths, a drift-free rational clock on manim's exact sample points, one bit-exact PCG64DXSM RNG, linear-light compositing with manim's gradient aesthetic preserved. Every deliberate difference is a documented **Behavior Note**. |
| Rendering | Analytic nonzero-winding coverage on the actual quadratic curves, true curve-distance strokes with round caps and principled joins, replacing the Reference's signed-alpha blending tricks and polyline ribbons, with 3b1b's lighting, palette, and ~1.5 px AA *feel* deliberately kept. |
| Determinism | `--reproducible` renders are **bit-identical** (raw frames, canonical PNGs, WAV) across the certified platform matrix, from a content-hashed input closure, at any thread count. |
| Performance | Retained render IR with revisioned caches and glyph instancing, adaptive edge-AA, frame-parallel pure segments, pipelined stages, SIMD build tiers, topology-aware render teams; a 96-core workstation saturates on a single scene while certified bits stay pinned. |
| Compatibility | `fmn-python` presents the `manimlib` module surface with real subclassing semantics, so scenes run **source-unedited** where the portal covers what they use. Measured over every Scene class in the pinned 3b1b/videos tree: 1,074 of 2,814 run to completion and write their final frame (38.2%, measured 2026-11-04 at `e8ce3762`). The unchanged 1,073-success floor passes. The [scene dashboard](docs/ratchet/scene_dashboard.md) classifies remaining failures and retains the earlier failed run. |
| Safety | `#![forbid(unsafe_code)]` in every authoritative crate (the PyO3 binding crate is the sole, isolated exception); the full transitive dependency closure is pinned, allowlisted, and audited. |
| Extras manim never had | The Studio (crash-isolated live iteration, scrubbing, inspection), WASM tiers, a terminal (kitty/sixel) preview, batch render farms, graph/dataframe/neural-network mobjects from the suite. |

---

## Quick example

The same scene, through both front doors.

**Python (`manimlib`-compatible, source-unedited):**

```python
from manimlib import *

class SquareToCircle(Scene):
    def construct(self):
        square = Square(side_length=2.0, color=BLUE)
        label  = Tex(r"\int_0^\infty e^{-x^2}\,dx = \frac{\sqrt{\pi}}{2}")
        label.next_to(square, UP)

        self.play(ShowCreation(square), Write(label))
        self.play(square.animate.rotate(PI / 4).set_fill(BLUE, opacity=0.5))
        self.play(Transform(square, Circle(radius=1.0, color=YELLOW)))
        self.wait()
```

```bash
# Latest release (v0.5.0 wheel): real rendered frames, no LaTeX installed, anywhere
fmn-python scene.py SquareToCircle --format png_sequence
fmn-python scene.py SquareToCircle --format gif            # native animated GIF
fmn-python scene.py SquareToCircle --format mp4            # through the optional ffmpeg boundary

# 1.0 target — fails closed today with capability exit 4:
fmn-python scene.py SquareToCircle -o                # renders and opens
```

**Rust (the native API):**

```rust,no_run
use fmn::prelude::*;

#[derive(Default)]
struct SquareToCircle;

impl SceneConstruct for SquareToCircle {
    fn construct(&mut self, stage: &mut Stage<'_>) -> fmn::Result<()> {
        let tex = TexEngine::new("fmd-math/pack/default", None)?;
        let square = stage.add(Square::new().side_length(2.0).color(BLUE))?;
        let label = stage.add(
            Tex::new(r"\int_0^\infty e^{-x^2}\,dx = \frac{\sqrt{\pi}}{2}").build(&tex)?,
        )?;
        stage.next_to(
            label, square, UP, DEFAULT_MOBJECT_TO_MOBJECT_BUFF, ORIGIN,
        );

        let write_label = write(stage.arena(), label);
        stage.play((show_creation(square), write_label))?;
        let restyle = square
            .animate()
            .rotate(PI / 4.0)?
            .set_opacity(0.5)?;
        stage.play(restyle)?;

        let circle = stage.arena_mut().add(Circle::new().radius(1.0).color(YELLOW));
        stage.play(Transform::new(square, circle))?;
        stage.wait(1.0)?;
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A PNG sequence through Lumen and Reel (crates/fmn/examples/square_to_circle.rs).
    let report = render(&mut SquareToCircle, RenderOptions::new("media/square_to_circle")?)?;
    println!("{} frames in {}", report.artifact.frame_count, report.artifact.path.display());
    Ok(())
}
```

The `Tex` mobject above is laid out by fmd-math from bundled Computer Modern (same paths, every platform, every time), and `MoveAlongPath`, dashes, tips, and tracers all place by *true* arc length.

Native scenes can wait for updater-driven state with
`stage.wait_until(10.0, |arena| arena.get_center(mob)[0] >= 1.0)?`, or use
`stage.wait_until_frames(240, predicate)?` for an exact frame budget that bypasses
presenter holds. During timed playback, the predicate reads the live arena after
each completed updater/event/capture boundary; an initially true predicate still
completes one frame when its budget is positive. Zero budgets never call it.
The seconds-based form follows configured presenter pauses, as ordinary `wait`
does. `stage.show()?` explicitly captures the current state through the active
renderer after zero-delta updaters and pending input, without advancing the clock
or adding a play segment. Bounds and callback/capture failures keep their typed
runtime errors.

`RenderOptions::with_format("still.png", RenderFormat::Png)` renders one final-state PNG after the scene completes. Animations and updaters keep their normal timing, and post-play edits appear in the still; intermediate captures count against the frame budget without being rasterized. The camera render route samples the final camera rig, and bundle rendering selects the last recorded sample. PNG publication preserves existing destinations and uses canonical bytes under certified determinism. `RenderFormat::Gif` and `RenderFormat::Y4m` select the other native codecs.

Native translucent surfaces can opt into camera-aware face ordering with `surface.always_sort_to_camera()`. The same builder is available on `TexturedSurface` and low-level `SurfaceMesh`; an existing native grid can be toggled through `arena.set_surface_camera_sorting(mob, true)?`. Use a configured camera render route, and set `depth_test: false` when painter-style alpha compositing is intended. Each frozen camera capture sorts faces by their first vertex along the direction from the valid points' bounding-box center toward the camera. Equal depths keep grid order. UV records and animation topology stay intact through alignment, regridding, copies, and snapshots. The policy orders faces within one surface; intersecting faces and separate objects still need an appropriate scene draw order. Snapshots containing the new policy use FMNA 1.10; ordinary scenes retain their existing 1.8/1.9 encoding.

For Y4M or opaque video output, `options.yuv_conversion = fmn::rendering::YuvConversionPolicy::Persistent` retains NV12/P010 conversion workers across frames. The renderer admits their extra output bands against `max_resident_bytes` before constructing the scene. Scoped conversion remains the default: persistent bands require an additional output copy, so worker reuse alone is not a throughput claim. Both policies use the same conversion arithmetic; RGBA/BGRA output is unaffected.

For MP4/MOV, enable the facade's `ffmpeg` feature (`fmn = { …, features = ["ffmpeg"] }`) and pass `RenderFormat::Mp4` or `RenderFormat::Mov`: frames go through the one sandboxed ffmpeg boundary, and any `scene_mut().add_sound(…)` cues are mixed natively and muxed. Hosts that govern processes themselves inject an `FfmpegCapability` instead. Without one, video is a named capability error, never a silent substitute.

Already-rendered chapters can be joined without rendering or encoding them
again. With the same `ffmpeg` feature, compose compatible, self-contained
MP4/MOV clips in the order you want:

```rust,no_run
use fmn::{VideoConcatOptions, concatenate_video};

let clips = vec!["intro.mp4".into(), "lesson.mp4".into(), "outro.mp4".into()];
let report = concatenate_video(&clips, VideoConcatOptions::new("complete.mp4"))?;
assert_eq!(report.inputs.len(), 3);
# Ok::<(), Box<dyn std::error::Error>>(())
```

The inputs must already have matching codecs, time bases and stream layouts.
The API preserves all streams and repeated clips, freezes and hashes its inputs
under explicit size limits, and publishes a new file atomically. An existing
destination is preserved. `concatenate_video_with_fs` accepts a source filesystem
and an explicit process capability; its receipt records source and output hashes
plus the exact ffmpeg invocation. Like other encoded video, the result is outside
the certified artifact set.

The native CLI exposes the same composition boundary:

```sh
fmn concat --output complete.mp4 intro.mp4 lesson.mp4 outro.mp4
fmn concat --robot --output repeat.mov opening.mov middle.mov opening.mov
```

Use `--ffmpeg /path/to/ffmpeg` to select the executable. The command defaults to
at most 1,024 input positions, 64 MiB per position and 256 MiB combined;
`--max-clips`, `--max-clip-bytes` and `--max-input-bytes` set those allowances.
Repeated inputs count each time. `--timeout`, `--max-log-bytes` and
`--max-output-bytes` bound the process separately. Robot output includes the
ordered input hashes, output hash, effective limits and process provenance.

Python callers can assemble the same clips through the native boundary:

```python
from fmn_python import concatenate_video

movie = concatenate_video(
    ["intro.mp4", "lesson.mp4", "outro.mp4"],
    "complete.mp4",
    max_input_bytes=512 * 1024 * 1024,
)
print(movie.destination, movie.bytes, movie.digest)
print(movie.as_dict())  # ordered input receipts, effective limits and tool provenance
```

`VideoConcatResult` and its `VideoClipResult` entries expose the native receipt.
The iterable is consumed once under `max_clips`; relative paths anchor to the
working directory at entry, including when a generator or `PathLike` runs user
code. Optional `workdir` selects an existing parent for private process jobs.
The native call releases the GIL during reads, process waits and publication.
It refuses active certified captures and preserves existing destinations.


Native Rust video can opt into **BT.2020/PQ HDR** with an explicit luminance
profile:

```rust,no_run
let mut options = RenderOptions::with_format("media/hdr.mp4", RenderFormat::Mp4)?;
options.hdr_pq = Some(HdrPqConfig::try_new(203.0, 1_000.0)?);
options.config.file_writer.video_codec = "auto".into(); // software libx265 for PQ
let report = render(&mut SquareToCircle, options)?;
assert_eq!(report.artifact.hdr_pq, Some(HdrPqConfig::default()));
```

Linear scene white (`1.0`) maps to 203 cd/m² here; brighter linear values retain
detail up to the explicit 1,000 cd/m² clipping limit. The native conversion
changes the primaries and transfer before 10-bit P010 quantization, and the
encoder receives matching BT.2020/PQ tags. Audio muxing preserves the encoded
video stream and those tags. Ordinary `p010le` output remains 10-bit SDR unless
this profile is selected. HDR requires standard mode, an opaque MP4/MOV,
identity gamma/saturation, scoped YUV conversion, and an encoder with verified
10-bit input support. The profile is recorded in the artifact receipt; it does
not fabricate HDR10 mastering-display or content-light metadata.

The native CLI exposes the default profile through `--hdr-pq`, including FMTL
recordings and batch rendering:

```sh
fmn --hdr-pq --vcodec auto --crf 18 --preset medium \
  --video_dir media @builtin circle_shift.v1
```

See the [HDR video guide](docs/HDR_PQ_VIDEO.md) for configuration and receipts,
and the [output contract](docs/FFMPEG_PROTOCOL.md#12-explicit-bt2020pq-hdr-output)
for the conversion details.

The Python portal uses the same HDR converter for ordinary rendering, pure
frame offload, camera scenes, and live recordings:

```sh
fmn-python scene.py MyScene --format mp4 --hdr-pq --vcodec auto \
  --resolution 1920x1080 --fps 30 --output media/scene.mp4
```

API callers can set `scene.file_writer.hdr_pq = True` before rendering or pass
`scene_kwargs={"file_writer_config": {"hdr_pq": True, "video_codec": "auto"}}`
to `render_scene`. The completed `RenderResult.hdr_pq` records the profile that
was actually used, including for a recording whose writer is later changed.

For raster assets, prepare an image once before constructing the scene:

```rust,no_run
use fmn::prelude::*;

struct Photo(PreparedImage);

impl SceneConstruct for Photo {
    fn construct(&mut self, stage: &mut Stage<'_>) -> fmn::Result<()> {
        stage.add(self.0.mobject().with_height(3.0))?;
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut loader = ImageLoader::new(ImageLoadOptions::default())?;
    let image = loader.load("assets/photo.png")?;
    println!("source SHA-256: {}", image.report().decode().source_digest);
    let mut options = RenderOptions::with_format("media/photo.png", RenderFormat::Png)?;
    options.camera = Some(options.camera_config()?);
    render(&mut Photo(image), options)?;
    Ok(())
}
```

`ImageLoader::load_with_fs(path, &fs)` accepts a host-supplied or virtual filesystem; `decode(&bytes)` accepts already-owned bytes. Files are read once under the input budget (64 MiB by default), and the prepared image shares immutable pixels across copies while preserving orientation, alpha, and PNG gamma intent. PNG/JPEG decoding is native. GIF/BMP/WebP/TIFF require an explicit `ImageLoadOptions::ffmpeg` capability; animated inputs select their first frame. With the `ffmpeg` feature, callers may explicitly set `Some(FfmpegCapability::host())`. Native inputs never discover or run that tool. Set `ImageLoadOptions::determinism` to the render's determinism mode: certified preparation refuses external decoding before discovery. Retain `image.report()` for the exact source and decoded-raster digests and any tool invocation; this receipt is not a complete scene input-closure manifest and is not automatically added to the render report.

For a standalone WAV soundtrack, call `render_soundtrack(&mut scene, SoundtrackRenderOptions::new("media/soundtrack.wav")?)`. The ordinary scene and its updaters execute once; `scene_mut().add_sound(…)` cues retain their offsets, gains, background ducking, and tails, with skipped time removed from the output clock. A cue-free scene produces silence of the correct duration. This route uses native PCM mixing and canonical signed 16-bit WAV publication without a pixel renderer or video encoder. PCM source decoding needs no external tool. `SoundtrackRenderOptions` exposes the sample rate/channel matrix, mixer worker ceiling, scene duration, source/decoded/prepared audio budgets, and a 64 MiB default artifact ceiling. Existing destinations are preserved, and the report includes actual sample frames, clipping counts, and the exact inputs decoded. To admit FLAC, MP3, AAC, Ogg, M4A/MP4, AIFF, or supported compressed WAV sources in standard mode, explicitly set `SoundtrackRenderOptions::ffmpeg` (for example `Some(FfmpegCapability::host())` with the `ffmpeg` feature). Discovery happens only when recognized source bytes require it; malformed native WAV and unknown containers never launch a tool. `ffmpeg_limits` bounds each governed decode, while source and cumulative decoded/prepared storage budgets stay in force. Certified mode refuses compressed decoding before discovery. `inputs` retains exact source snapshots and normalized PCM digests, and `audio_decodes` records tool identity, argv and decoded artifacts. The standalone CLI uses the same source path for `--format wav`, with `--ffmpeg` and the four ffmpeg resource flags controlling that optional capability.

The example below creates a short PCM pulse in memory. `SoundData` freezes the samples as shared canonical WAV bytes; `add_sound_data` uses the same timing and gain semantics as file-backed `add_sound`, without a temporary source file. Soundtrack receipts expose a typed `source` and its content identity.

```rust,no_run
use fmn::prelude::*;

struct Pulse(SoundData);

impl SceneConstruct for Pulse {
    fn construct(&mut self, stage: &mut Stage<'_>) -> fmn::Result<()> {
        stage.scene_mut().add_sound_data(self.0.clone(), 0.0, None, None)?;
        stage.wait(3.0)?;
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pulse = SoundData::from_audio(
        &WavAudio {
            channels: 1,
            channel_mask: None,
            sample_rate: 48_000,
            format: SampleFormat::F32,
            samples: vec![0.25; 4_800],
        },
        SoundDataLimits::default(),
    )?;
    let mut audio = SoundtrackRenderOptions::new("media/soundtrack.wav")?;
    audio.mixer.sample_rate = 48_000;
    audio.mixer.channels = 2;
    let report = render_soundtrack(&mut Pulse(pulse), audio)?;
    println!("{} sample frames in {}", report.artifact.sample_frames, report.artifact.path.display());
    Ok(())
}
```

Native WAV sources may also carry an explicit speaker layout: use `channel_mask: Some(ChannelLayout::Surround5Point1.mask())` for interleaved 5.1 PCM, or preserve the mask by admitting WAV bytes through `SoundData::from_wav_bytes`. The native mixer accepts the documented 2.1 through 7.1 layouts. Its default stereo output uses a deterministic downmix; select an explicit native output layout to retain surround speakers:

```rust,no_run
# use fmn::prelude::*;
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let mut audio = SoundtrackRenderOptions::new("media/surround.wav")?;
audio.mixer = audio.mixer.with_channel_layout(ChannelLayout::Surround5Point1Side);
# Ok(())
# }
```

The mixer retains matching speakers, including LFE, and writes the selected mask in a native extensible WAV header. The report exposes the actual `channel_mask`; exact artifact budgets include the larger header. Unlabelled multichannel audio and mismatched masks return typed layout errors. The exact matrix and LFE policy are documented in [BN-14](docs/behavior_notes/BN-14-sample-exact-sound.md).

Portable FMTL recordings also preserve surround speakers. Set
`BundleSoundtrackOptions::mixer` with `with_channel_layout` when exporting a
scene. The versioned recording retains its mask through replay, excerpts,
silence padding and native CLI WAV extraction. Existing mono/stereo recordings
keep their encoding. Browser players display a stereo preview label for
surround listening while retaining the original recording's speaker data.

Python bundle export selects the same layout with `audio=True`,
`audio_channels=6`, and `audio_channel_mask=0x60f` for side-speaker 5.1.
The portal CLI accepts `--bundle-audio --bundle-audio-channels 6
--bundle-audio-channel-mask 0x60f`; decimal masks are accepted too. Invalid or
mismatched layouts fail before authored scene construction.

### Live complex numbers and formulas (Rust)

`DecimalNumber::new((real, imaginary))` and `DecimalMatrix::new` accept
complex values directly. Real readouts still use `f64`. The same cached native
glyphs, bounded formatting, and value animations serve both types; a complex
animation interpolates its real and imaginary components together. Zero
components are hidden by default, and `.hide_zero_components_on_complex(false)`
keeps both visible.

To animate a value inside a formula, bind the source selection to an explicit
decimal. This accepts a complex literal or a symbol without parsing it as a
real number. The installed slot inherits the selected ink's paint and affine
placement, fits its initial width, and keeps its handle and fixed edge as
its glyphs change:

```rust,no_run
use fmn::prelude::*;

struct ComplexReadout;

impl SceneConstruct for ComplexReadout {
    fn construct(&mut self, stage: &mut Stage<'_>) -> fmn::Result<()> {
        let book = FontBook::bundled().map_err(fmn::library::TextMobjectError::Text)?;
        let formula = Tex::new("z=1.0+2.0i").build(stage.tex_engine()?)?;
        let spans = formula.span_map();
        let root = stage.add(formula)?;
        let mut formula = TexSpanBinding::new(stage.arena(), root, spans)?;
        let number = formula.make_value_changeable(
            stage.arena_mut(),
            "1.0+2.0i",
            0,
            DecimalNumber::new((1.0, 2.0)).num_decimal_places(1),
            &book,
        )?;
        let (slot, decimal) = number.into_parts();
        stage.play(change_decimal_to_value(slot, decimal, book, (0.0, -3.0))?)?;
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    render(&mut ComplexReadout, RenderOptions::new("media/complex-readout")?)?;
    Ok(())
}
```

`make_values_changeable` binds every occurrence to its own independent slot.
The existing `make_number_changeable` method still reads an initial real value
from its source literal. Invalid complex components, excessive formatting,
and ambiguous source selections return errors before changing the live formula.
See [BN-08](docs/behavior_notes/BN-08-de-texed-natives.md) for exact zero,
rounding, and character-budget behavior.

### Live speech and thought bubbles (Rust)

`SpeechBubble::add_to` and `ThoughtBubble::add_to` wrap existing native content
without copying its handle. The returned `Bubble` supports fitting, pinning,
flipping, replacing or clearing content, and resizing its body after content
changes. Add its root to the scene and animate it like any other family:

```rust,no_run
use fmn::prelude::*;

fn add_answer(stage: &mut Stage<'_>, speaker: Mob) -> fmn::Result<Bubble> {
    let tex = TexEngine::new("fmd-math/pack/default", None)?;
    let answer = stage.arena_mut().add(Tex::new("x = 42").build(&tex)?);
    let mut bubble = SpeechBubble::new().add_to(stage.arena_mut(), Some(answer))?;
    bubble.pin_to(stage.arena_mut(), speaker, true)?;
    stage.arena_mut().add_to_scene(bubble.mobject())?;
    Ok(bubble)
}
```

`resize_to_content(arena, buff)` rebuilds the outline while preserving body
handles, paint and updaters. `add_content_with_buff` fits replacement content;
`clear` detaches it while leaving it alive for other uses. Pinning is explicit:
call `pin_to` again after moving the speaker. Thought bubbles take the scene's
RNG stream at construction and retain their original cloud noise on resize.
For a custom SVG outline, use `Bubble::from_document` with your own parsed SVG.

### Live neural-network values (Rust)

Supply layer sizes, activations and weights from your own model or training
loop. `NeuralNetworkMobject::add_to` installs the visual family and returns a
`NeuralNetworkBinding`; `sync_values` refreshes its neuron colors and synapse
colors, widths and opacity while preserving handles, geometry and placement.
Use a direct refresh for discrete changes or a fallible updater for live values:

```rust,no_run
use fmn::prelude::*;
use std::{cell::RefCell, rc::Rc};

struct TrainingReadout;

impl SceneConstruct for TrainingReadout {
    fn construct(&mut self, stage: &mut Stage<'_>) -> fmn::Result<()> {
        let mut model = NeuralNetworkMobject::from_layer_sizes(&[2, 4, 1])?;
        let mut live = model.add_to(stage.arena_mut())?;
        let root = live.mobject();
        stage.arena_mut().add_to_scene(root)?;

        model.set_layer_activations(1, &[0.2, 0.5, 0.8, 1.0])?;
        model.set_synapse_weight(0, 0, 3, -0.9)?;
        live.sync_values(stage.arena_mut(), &model)?;

        let values = Rc::new(RefCell::new(model));
        let source = Rc::clone(&values);
        let updater = stage.arena_mut().add_try_updater(
            root,
            move |arena, _| {
                live.sync_values(arena, &source.borrow())
                    .map_err(|error| UpdaterError::callback("neural values", error))
            },
            false,
        )?;

        // Updates from the caller reach the same objects on the next tick.
        values.borrow_mut().set_neuron_activation(2, 0, 0.95)?;
        stage.wait(1.0)?;
        stage.arena_mut().remove_updater(root, updater);
        Ok(())
    }
}
```

Before moving the binding into an updater, use `live.neuron(layer, index)` or
`live.synapse(layer, from, to)` to retain individual `Mob` handles for ordinary
animations. Compressed layers show the first and last neurons with their
original model indices; elided neurons and connections return `None`. Configure
the display cap and layout before installing the binding.

Refreshes require the same layer sizes, configuration and bound family shape.
Deleting, regrouping or replacing a bound child requires a new binding;
removing the root from the draw list and readding it is supported. Invalid
displayed values or a stale binding fail before any style update. Neuron opacity
and stroke styling remain caller-controlled, and unchanged values leave record
revisions unchanged. A live updater makes its playback segment stateful under
the normal purity rules.

For a long-form example ("Made with FrankenManim"), [`crates/fmn/examples/hoeffding_d`](crates/fmn/examples/hoeffding_d/main.rs) is an eight-chapter explainer of Hoeffding's D, about 4,000 lines of Rust, paired with a source-unedited Python portal counterpart in [`crates/fmn-python/tests/hoeffding_portal.py`](crates/fmn-python/tests/hoeffding_portal.py). It runs over four minutes at 1080p60 (`15,144` frames) with a procedurally synthesized score mixed natively and muxed through the governed `ffmpeg` boundary (`render_matrix.hoeffding_d_full_mp4.v1`). Its readouts recompute the statistic from live dot positions every frame. Run `cargo run --release -p fmn --example hoeffding_d -- render all` for MP4 (ffmpeg on `PATH`), or add `--format png --res 480x270 --fps 15` for a fully native draft. The e2e suite renders all eight native chapters (`render_matrix.hoeffding_d_chapters.v1`) and the portal segments (`render_matrix.hoeffding_d_portal.v1`) on every commit.

---

## The design commitments

No single trick makes this a leapfrog. The composition does.

| Commitment | One-line statement |
|---|---|
| **API compatibility, semantic fidelity** | manim's classes, constructors, lifecycle, and conventions carry over exactly, and under those names the engine does the *correct* thing. Output identity with Python manim is an explicit non-goal. |
| **No MVP** | Every subsystem is specified at full strength; sequencing is by dependency, not scope reduction. Gate G0 retires the load-bearing unknowns as compile-tested spikes before any interface freezes. |
| **Sovereignty: one external tool** | ffmpeg, sandboxed and optional, for encode/mux/transcode, because owning a modern video encoder would be vanity. Everything else, *especially typesetting*, is native. |
| **Determinism as a product feature** | With LaTeX and Pango gone from every path, the pipeline up to the encode boundary is closed: same content-hashed input ⇒ bit-identical frames across the certified matrix. |
| **Two front doors, one engine** | A first-class CPython-free Rust API/CLI and the optional `fmn-python` wheel, a PyO3 `manimlib` loaded by a supported host interpreter. |
| **One semantics, many engines** | Lumen is one renderer *semantically*: certified CPU, fast CPU, and the GPU Accelerator Annex share the render IR and the test corpus, never a lowest-common-denominator kernel. |
| **Pinned bits, free scheduler** | Wherever bits are promised, every schedule must reproduce them exactly; everywhere else the scheduler is free. Performance is architecture, not a late micro-optimization pass. |

---

## Design philosophy

The constitutional constraints the whole system is built under. They read like restrictions; they are the moat.

1. **The dependency closure is governed.** Authoritative crates introduce no new unreviewed runtime dependencies beyond `std`, the exact pinned nightly, and the Dicklesworthstone FrankenSuite: `franken_numpy`, `frankenscipy`, `franken_markdown` (which this program extends with `fmd-font` and `fmd-math`), `franken_networkx`, `frankenpandas`, `frankentorch`, `asupersync`. The complete transitive closure is pinned, per-package allowlisted, and audited for `unsafe` and native-code exposure; CI fails on any unlisted package.
2. **One external tool, ever.** ffmpeg is the only subprocess the engine will invoke, under a full security protocol (argv-only, private temp dirs, timeouts, output limits, content-hash into provenance), and its absence yields a *capability error naming the alternative*, never a silent substitution. No TeX, no font tooling, no downloader. Standalone `fmn` never embeds, locates, or spawns CPython; a host interpreter imports the optional portal.
3. **Memory safety is structural.** `#![forbid(unsafe_code)]` in every authoritative crate; `fmn-python` is the sole exception, and ADR-0015 restricts project-authored unsafe there to two CPython buffer slots. SIMD is `std::simd` in crate-wide build tiers selected by SUITE.lock flags and `cfg(target_feature)`; ADR-0016 forbids function-level `#[target_feature]`, and no `unsafe` dispatch trampoline exists anywhere.
4. **Correct by default, documented when different.** True arc length, one RNG, the rational clock, defined color, fixed Reference bugs: every divergence from Python manim is deliberate, correct, and written up as a migration-guide Behavior Note. There is no quirk-replication obligation anywhere in the program.
5. **The parallelism contract binds everything.** A frame's bits are a pure function of *(state snapshot, alpha, frame-indexed RNG, input closure)*, never of thread count, scheduling order, or machine load. Three refusals are permanent: GPU work in the certified path, adaptive frame sampling, and per-thread RNG consumed in completion order.
6. **Correctness and beauty outrank speed, always.** Self-goldens are bit-locked merge blockers; the Look Gallery judges every renderer change against captured Reference imagery; a faster path that drifts a result is reverted, not landed.

---

## How it works

`franken_manim` is ten named subsystems, from the two front doors down to the pixels:

```text
            ┌──────────────────────── two front doors ────────────────────────┐
            │   Rust API (fmn)                     fmn-python (`import manimlib`)│
            └───────────────┬──────────────────────────────┬───────────────────┘
                            ▼                              ▼
   ┌──────────── PROSCENIUM: scene runtime, events, Studio, CLI ──────────────┐
   └───────┬───────────────────────────┬──────────────────────────┬───────────┘
           ▼                           ▼                          ▼
   CHOREO: animation engine    MARIONETTE: mobject engine    MENAGERIE+ATLAS:
   Animation trait · clock     RecordBuffer arena · family   the 161-class
   timeline algebra · align    tree · styles · updaters      mobject library
           │                           │                          │
           └───────────┬───────────────┴───────────┬──────────────┘
                       ▼                           ▼
              CHISEL: geometry kernel      SCRIBE: text & math typesetting
              true math, manim layout      fmd-font + fmd-math (native TeX)
                       │                           │
                       └────────────┬──────────────┘
                                    ▼
                     LUMEN: the renderer (analytic, beautiful, deterministic)
                                    ▼
                     REEL: output (native codecs · the one ffmpeg boundary)
   ────────────────────────────────────────────────────────────────────────────
   SUBSTRATE: fmn-core/dmath/hash/config/platform/frame/codec/cache
   GAUNTLET (fmn-conformance): ledger · self-goldens · Look Gallery · gates
```

- **Substrate:** mixed-precision numeric doctrine (semantic geometry in f64; the Reference's f32 record dtypes kept as API surface); one seeded RNG, PCG64DXSM with named substreams and *keyed per-frame forks*, the property that makes frame-parallel rendering replay-identical by construction; `fmn-dmath`, an owned deterministic elementary-function layer, because `std`'s transcendentals differ across platforms and this engine is transcendental-dense; canonical hashing and versioned serialization; capability traits for filesystem/clock/process/network plus `HardwareTopology` introspection.
- **Chisel (geometry):** the shared-anchor quadratic-Bézier path model implemented formally; **one** error-bounded cubic→quadratic converter serving every path (API, SVG, fonts, smoothing); a true arc-length layer with an inverse-arclength LUT so `point_from_proportion` and `MoveAlongPath` are constant-speed under the original names; planar path booleans with a certified flatten-and-clip fallback shipping first; a hardened SVG document processor; adaptive isolines; space_ops with scipy-`Rotation` conventions fixed as documented semantics.
- **Marionette (mobjects):** a `Stage` arena with generational handles and CoW snapshots; the `RecordBuffer`, interleaved f32 records with live zero-copy NumPy structured views under a specified view protocol, backed by lazy, revisioned struct-of-arrays render mirrors so the hot loops never read the compatibility layout; manim's copy semantics implemented to the letter; the full positional API locked by fixtures; the Reference's render-order model kept as semantics; insertion-ordered updaters (with the Reference's double-call bug fixed) and the `.animate` builder's real rules.
- **Choreo (animation):** the `Animation` lifecycle exactly; the **RationalFrameClock**, i64 frame arithmetic emitting manim's exact nominal sample points with zero drift; the six-step frame order preserved verbatim (scenes depend on it), with an immutable **FramePacket** frozen at capture so everything downstream can pipeline; 80 animation classes as parameterizations of five mechanisms; and **segment purity classification**: `play()` segments whose frames depend only on the begin-state snapshot and alpha are automatically rendered embarrassingly parallel across frames.
- **Lumen (rendering):** tiled scanline nonzero-winding coverage evaluated *analytically on the curves*, with no triangulation and no signed-alpha tricks; true curve-distance strokes with round caps, real joins, and arc-length width interpolation; the Reference's lighting model, projection constants, palette, glow falloff, and ~1.5 px AA feel ported deliberately as the calibrated look; adaptive coverage AA (interiors as vectorized spans, supersampling only at complex edges); a **retained** compiled render IR with per-resource revisions, primitive-hint fast paths, glyph/shape instancing, two-level binning, painter-order-safe occlusion pruning, and a retained compositor whose reused tiles are byte-identical, so tile reuse works even under `certified`.
- **Scribe (typesetting):** native text shaping and layout over `fmd-font`; **fmd-math** for TeX mathematics: the eight atom classes, the inter-atom spacing table, style propagation, Appendix-G placement parameters over hand-calibrated math metrics for the bundled faces, extensible delimiters with drawn-path construction as the universal fallback, `\newcommand`-tier macros and preamble packs. Every glyph carries source-span provenance natively, so `isolate`, `tex_to_color_map`, and `TransformMatchingTex` consume a span map instead of manim's render-twice-and-align hack. Unsupported constructs fail as precise, named errors feeding a **public coverage ratchet**.
- **Menagerie + Atlas (the library):** all 161 non-runtime classes (geometry lineages with one consistent arc-density rule, coordinate systems and plotting on native text, vector fields and StreamLines on a tuned adaptive RK45, 3D solids and surfaces with the kept lighting), plus the **de-TeX'd natives**: `Brace` as a parametric path generator, Matrix brackets from the extensible-delimiter engine, `DecimalNumber` as pure text, so the incidental classes no longer route through a typesetter at all.
- **Proscenium (runtime):** the scene state machine on the rational clock; events and `InteractiveScene`; live iteration without `dlopen`, via a supervisor with isolated scene-worker subprocesses, incremental rebuild, checkpoint restore, and journal replay with an effect model; the **Studio** (loopback-only, capability-token security, multipart-PNG stream with optional governed MJPEG delivery, timeline scrubbing, family/record/span-map inspector, debug overlays, kitty/sixel TUI); the `fmn` CLI with manim's flag surface and `fmn doctor`.
- **Reel (output):** native PNG (full color-type matrix) / JPEG decode / GIF / y4m / WAV codecs; PNG sequences encoded in parallel with fixed DEFLATE block boundaries so bytes are deterministic on any thread count; an ordered asynchronous emitter over preallocated frame rings; and the **negotiated ffmpeg boundary**, where pixel format (RGBA/NV12/P010), orientation, transfer, and encoder are negotiated per job, hardware encoders (VideoToolbox/NVENC) are available as a standard-mode knob, and everything is fingerprinted into provenance.
- **Gauntlet (verification):** the symbol-granular Parity Ledger generated from one API schema shared by both front doors; correctness oracles against analytic ground truths and TeX's published rules; bit-locked self-goldens as the merge gate; the human-judged Look Gallery; an engine-equivalence suite holding fast-CPU and GPU engines to a versioned visual budget against certified frames; parser fuzzing with resource budgets; and eight CI-enforced performance gates.

The full census lives in [`COMPREHENSIVE_PLAN_FOR_THE_DESIGN_OF_FRANKEN_MANIM.md`](./docs/planning/COMPREHENSIVE_PLAN_FOR_THE_DESIGN_OF_FRANKEN_MANIM.md): the verified 257-class Reference census, the dependency displacement map, every subsystem contract, and the workstream/gate program.

## How it compares

Honest framing. `franken_manim` is the only entry that combines a one-binary install, native TeX typesetting, certified bit-reproducible output, and source compatibility with existing manim scenes.

| | `franken_manim` | manim (3b1b) | Manim CE | Motion Canvas | Remotion |
|---|---|---|---|---|---|
| Language / runtime | Pure Rust, one binary | Python + OpenGL | Python + Cairo/OpenGL | TypeScript + browser | TypeScript + Chromium |
| Install footprint | Native binary (+ optional Python portal / ffmpeg) | LaTeX + Pango + GL + ~30 pkgs | LaTeX + Pango + ~30 pkgs | Node toolchain | Node + headless Chromium |
| TeX mathematics | **Native (fmd-math), bundled CM** | External LaTeX + dvisvgm | External LaTeX + dvisvgm | ✗ (KaTeX via web) | ✗ (web libs) |
| Geometry correctness | True arc length, error-bounded conversion, analytic coverage | Chord heuristics, polyline strokes | Chord heuristics | Browser canvas | Browser canvas |
| Deterministic output | **Bit-identical certified renders, cross-platform, any thread count** | ✗ | ✗ | ✗ | ✗ |
| Existing manim scenes | ◐ source-unedited via `fmn-python`; 38.2% of the 3b1b corpus runs to completion (2026-11-02, `fe90a340`; [dashboard](docs/ratchet/scene_dashboard.md)) | — | Dialect-divergent | ✗ | ✗ |
| Headless / server | ✓ trivially | Painful (GL + LaTeX container) | Painful | Node required | Chromium required |
| WASM / browser | ✓ tiered (frame renderer, timeline player) | ✗ | ✗ | ✓ (is the browser) | ✓ (is the browser) |
| Live iteration | Studio: crash-isolated worker, checkpoints, scrubbing | IPython embed | Jupyter | ✓ editor | ✓ editor |
| Scaling | Frame-parallel + pipelined + SIMD tiers + optional GPU annex | Single-threaded Python | Single-threaded Python | Browser-bound | Parallel via cloud renders |

### Install footprint, measured

A real-world check is a separate showcase crate, the Hoeffding's D explainer: a narrated 4K video, 8 min 27 s long with 7 min 21 s of narration, with formulas, live plots and animations. It was written against the native `fmn` facade and compiles to a single 9.2 MB binary. These figures were measured on macOS arm64 in October 2026, and exclude narration.

| What you install to make that video | Download | Installed |
|---|---|---|
| **franken_manim**: the explainer binary (9,242,880 B) or `fmn` (13,030,096 B), plus Homebrew ffmpeg for MP4 | **58–62 MB** | **154–158 MB** |
| manim CE 0.21 + MacTeX 2026 (the docs' recommendation) | 7,001.8 MB | 10,875.4 MB |
| manim CE 0.21 + BasicTeX + manim's tlmgr extras (the smallest LaTeX that works) | 351.5 MB | 865.4 MB |
| manimgl 1.7.2 + MacTeX 2026 | 7,059.1 MB | 11,064.1 MB |
| Linux: manim CE + `texlive-full` (the docs' Linux recommendation) | 4,679.3 MB | 9,472.4 MB |

- **What's in the binary.** `fmn` links only libSystem, libobjc, libiconv and four system frameworks. The fmd-math TeX engine and its Computer Modern and IBM Plex fonts are compiled in.
- **Proof that nothing external is used.** Sandboxed so it couldn't read MacTeX, Homebrew or any system font folder, the explainer still typeset its formulas byte-identically.
- **What the legacy rows include.** A uv-managed CPython, the wheels, Homebrew `cairo pkg-config` (plus `ffmpeg` for manimgl) and the LaTeX distribution.
- **Not counted.** The Xcode Command Line Tools that pycairo needs in order to compile: 1.96 GB.

## The `fmn` CLI

> The CLI keeps the Reference's flag surface where it still means something, with exit codes and flag interactions pinned in the API schema. Every command in the first block exits 0 with the latest release (v0.5.0). The last block is the 1.0 target contract and fails closed today. Standalone `fmn` renders built-in scenes and compiled FMTL/1 bundles; your own scenes reach it through the Rust library (or the Python portal). Releases through v0.4.0 rendered the vector 2D path vertically mirrored (fm-sq8.9); v0.5.0 is upright.

```bash
# The shipped native G1 corpus renders through the standalone CPython-free binary
fmn --format png_sequence --resolution 640x360 @builtin circle_shift.v1
fmn --format png --resolution 640x360 @builtin circle_shift.v1    # final-state still
fmn --format gif --resolution 640x360 @builtin circle_shift.v1
fmn --format y4m --resolution 640x360 @builtin circle_shift.v1
fmn --write_all --format png_sequence @builtin

# Optional video output traverses the fingerprinted, sandboxed ffmpeg boundary
fmn --format video --resolution 640x360 @builtin circle_shift.v1
fmn --format video --transparent --resolution 640x360 @builtin circle_shift.v1

# The native audio demo resolves its cue asset from this directory.
(cd crates/fmn/assets && fmn --format video --resolution 640x360 \
  --video_dir ../../../media @builtin sound_cue.v1)

# Certified artifacts stop before ffmpeg: canonical frames are the promised bits
fmn --reproducible --format png_sequence @builtin circle_shift.v1

# Compiled FMTL/1 scenes use the same Lumen/Reel render path and fixed artifact fps.
# A bundle binds the renderer and animation-law versions it was written for
# (v0.4.0 refuses the checked-in demo bundle; v0.5.0 plays it).
fmn --format png_sequence demo/wasm/bundle.fmtl DemoTimeline

# Batch farms under asupersync, with budgets and per-scene manifests
fmn batch --format png_sequence --video_dir ./media \
  @builtin circle_shift.v1 rectangle_shift.v1

# Capabilities: ffmpeg fingerprint + hardware encoders, fonts, cache, ExecutionPlan
fmn doctor

# Explicit standard CPU tile calibration at the configured resolution
# (up to 1920x1080 pixels; cached by hardware, tier and render context)
fmn doctor --autotune --threads 4

# Python sources use the separately installed portal
# (see docs/dist/python_wheel.md for the exact contract). The v0.5.0 wheel:
fmn-python --version
fmn-python --list-scenes scene.py
fmn-python --construct-only scene.py SquareToCircle        # lifecycle diagnostic; no pixels claimed
fmn-python scene.py SquareToCircle --format png_sequence   # real Lumen/Reel frames, atomically published
fmn-python scene.py SquareToCircle --format png            # atomic final-state still
fmn-python scene.py SquareToCircle --format png_sequence \
  --resolution 640x360 --fps 30 --threads 4 --video_dir ./media
fmn-python scene.py SquareToCircle --format gif            # native animated GIF
fmn-python scene.py SquareToCircle --format y4m            # native YUV video stream
fmn-python scene.py SquareToCircle --format svg            # final-state SVG still
fmn-python scene.py SquareToCircle --format mp4            # also mov; through the optional ffmpeg boundary
fmn-python scene.py SquareToCircle --format png --reproducible   # certified png/png_sequence/wav + sidecar manifest
fmn-python scene.py --write_all --format png_sequence      # every scene in the file
fmn-python studio scene.py SquareToCircle                  # browser Studio: scrub, inspect, overlays
```

Native CLI video exports mix live scene sound cues at 48 kHz stereo, then mux
AAC while copying the encoded video stream. PCM WAV inputs decode natively;
other supported audio containers use the same governed ffmpeg capability as
video. Animation ranges remove skipped time from cue placement. `--subdivide`
reuses the builtin's required counting pass and mixes each clip's absolute
sample window, preserving sounds that cross clip boundaries and cropping cue
tails to the clip. Whole-scene exports retain cue tails past the picture.
Robot output reports the soundtrack, source and PCM hashes, all encode/mux
invocations, and audio decode invocations separately. The same receipts enter
the video manifest. See [BN-14](docs/behavior_notes/BN-14-sample-exact-sound.md).

The portal commands below are the **1.0 target contract**, not shipped behavior:
today they fail closed with capability exit 4, because their input-closure,
provenance, opener, or render-flag contracts have not landed
([wheel policy](docs/dist/python_wheel.md)).

```bash
# 1.0 target — fail closed today (capability exit 4)
fmn-python scene.py SquareToCircle -o                 # write and open
fmn-python scene.py SquareToCircle -so                # skip to the end, show final frame
fmn-python scene.py SquareToCircle --uhd --transparent --vcodec prores_ks   # 1.0 target — unrecognized today (exit 2); the other rows below are capability refusals (exit 4)

# Standalone scene autoreload without Studio
fmn-python scene.py SquareToCircle --autoreload
```

## The browser demo (W5 wasm tier 1)

The frame renderer compiles to `wasm32-unknown-unknown` and draws to a
`<canvas>`. The default import is single-threaded; a distinct
`fmn-wasm/threads` subpath distributes independent frames across module
workers over an actually shared Wasm memory. Wasm is not in the certified
matrix, but standard-mode determinism holds:

```bash
wasm-pack build --target web --out-dir ../../demo/wasm/pkg crates/fmn-wasm
python3 -m http.server 8080 --directory demo/wasm   # open http://localhost:8080/
```

See `demo/wasm/README.md` for the `cargo` + `wasm-bindgen` CLI fallback and
the R19 artifact-size budget (`crates/fmn-wasm/SIZE_BUDGET.tsv`). The shipped
npm artifact has a separate release gate:

```bash
scripts/check_wasm_package.sh   # pack + publish dry-run + webpack + Chromium
```

That gate consumes the actual tarball in a fresh npm project, renders both a
primitive scene and the FMTL player in Chromium, exercises a two-worker
shared-memory frame batch under COOP/COEP, proves serial/threaded pixel
equivalence, verifies non-isolated startup refuses instead of falling back,
and checks version lockstep,
the exact package inventory, bundled license texts, and raw/gzip size ceilings.

## The timeline player (W5 wasm tier 2)

`demo/wasm/player.html` plays a **serialized timeline bundle** (FMTL/1,
`docs/FMNT1_TIMELINE_BUNDLE.md`) with no scene code in the browser:
`FmnPlayer` decodes the bundle, reconstructs pure segments from their
begin/end snapshots through the contract's record-lerp law (stateful
segments replay recorded snapshots), and renders through the same tier-1
path — with scrub, seek, and label jumps:

```bash
cargo run -p fmn-wasm --example export_bundle   # writes demo/wasm/bundle.fmtl
python3 -m http.server 8080 --directory demo/wasm   # open http://localhost:8080/player.html
```

## Installation

**1. Install script (recommended).** Detects your platform, fetches and SHA-256 verifies the published native release archive, and installs `fmn`:

```bash
curl -fsSL https://raw.githubusercontent.com/Dicklesworthstone/franken_manim/main/scripts/install.sh | bash
```

**2. From source** (requires the pinned nightly toolchain, which `rust-toolchain.toml` auto-selects):

```bash
git clone https://github.com/Dicklesworthstone/franken_manim
cd franken_manim
cargo build --release -p fmn-cli --features cli,batch  # produces target/release/fmn
```

**3. Embedded, as a Rust library:**

```toml
# Cargo.toml
[dependencies]
fmn = { git = "https://github.com/Dicklesworthstone/franken_manim" }
```

**4. As the optional Python portal** (requires a supported host CPython and NumPy; wheels bundle the engine and fonts, not an interpreter):

```bash
# Not yet on PyPI: install the cp313 wheel for your platform from the GitHub release
pip install https://github.com/Dicklesworthstone/franken_manim/releases/download/v0.5.0/franken_manim-0.5.0-cp313-cp313-manylinux_2_34_x86_64.whl
python -c "from manimlib import *"    # the pinned manimlib surface, no LaTeX anywhere
fmn-python --version                   # portal entry point; distinct from standalone fmn
```

> **Current pre-1.0 status.** The published v0.5.0 wheel (CPython 3.13,
> linux-x86-64 / macOS arm64 / Windows) exposes the exact 663-name `manimlib`
> import surface and renders `png`, `png_sequence`, animated `gif`, `y4m`,
> `svg`, a 48 kHz `wav` soundtrack from `Scene.add_sound` cues, and `mp4`/`mov`
> through the optional ffmpeg boundary; `--reproducible` covers
> png/png_sequence/wav with a sidecar manifest, `--write_all` renders every
> scene in a file, and `fmn-python studio` serves the Python Studio. Text and
> Tex render upright (v0.4.0's mirrored text is fixed). `--resolution`,
> `--fps`, `--threads` and `--video_dir` are supported; `--construct-only` is
> a non-rendering lifecycle diagnostic. The eight allowlisted source-unedited
> corpus scenes (VIDEO_CORPUS.lock) reach decodable, non-uniform final PNGs;
> real 3b1b scenes also need the era's own imports (`tqdm`) installed. The
> opener flags (`-o`, `-so`) still fail closed with capability exit 4. See the
> [wheel/namespace policy](docs/dist/python_wheel.md).

## Quick start

```bash
# 1. Write a scene; this is ordinary manim code
cat > hello.py <<'EOF'
from manimlib import *

class Hello(Scene):
    def construct(self):
        title = Text("FrankenManim", font_size=72)
        formula = Tex(r"e^{i\pi} + 1 = 0")
        formula.next_to(title, DOWN)
        self.play(Write(title), FadeIn(formula, shift=UP))
        self.play(formula.animate.set_color_by_tex("i", YELLOW))
        self.wait()
EOF

# 2. Render it through the Python portal; no LaTeX is installed
fmn-python hello.py Hello --format png_sequence --video_dir ./media

# 3. Look at the frames it atomically published
sha256sum ./media/**/*.png

# 4. Iterate live with crash isolation, scrub and inspect in the browser Studio
fmn-python studio hello.py Hello
```

The rest of the loop is the **1.0 target** (`-o` fails closed today with
capability exit 4):

```bash
# Render and open
fmn-python hello.py Hello -o

# Prove it's reproducible on every certified platform: same bytes on your
# laptop and your server (single-host identity holds in v0.5.0; the
# cross-platform matrix has not been re-verified since the 2026-09-24 CI run)
fmn-python hello.py Hello --reproducible
```

## Configuration

`fmn` reads the Reference's config file shapes exactly (defaults → user file → CLI). The `tex_templates.yml` concept is reborn as **fmd-math preamble packs** (named macro/symbol bundles), with a compatibility mapping for the common templates.

The native spellings below and the Reference spellings resolve to the same typed fields:

| Native spelling | Reference spelling |
|---|---|
| `style.font` | `text.font` |
| `style.tex_pack` | `tex.template` |
| `output.vcodec` | `file_writer.video_codec` |
| `output.pix_fmt` | `file_writer.pixel_format` |
| `directories.output` | `directories.subdirs.output` |
| `directories.raster_images` | `directories.subdirs.raster_images` |

The other built-in asset subdirectories accept the same flat spelling. Each layer is normalized **before** merging, so a later file or CLI setting wins even when it uses the other spelling. Within one layer, equal values coalesce; different values are refused with both key names. Effective configuration and C4 provenance use the canonical fields, so changing a spelling alone does not change the identity.

Native scene authors use `stage.text(...)` or `stage.markup_text(...)` with `stage.font_book()?` to inherit the scene's configured font; explicit builder and markup font choices still win. `stage.tex_engine()?` uses the configured math pack. Python `Text`, `MarkupText`, and `Tex` capture their defaults when constructed inside the scene's configuration scope, so later scope changes do not alter an existing object. Fonts come from the bundled font book; an unavailable font or pack produces a named error.

```yaml
# custom_config.yml
directories:
  output: "./media"
  raster_images: "./assets"

camera:
  resolution: (1920, 1080)      # Reference tuple-string syntax
  fps: 30
  background_color: "#333333"

style:
  font: "Computer Modern"        # bundled; nothing depends on host fonts
  tex_pack: "default"            # fmd-math preamble pack (macros, symbol sets)

determinism:
  mode: "standard"               # standard | certified  (CLI: --reproducible)
  seed: 42                       # one PCG64DXSM stream, named substreams

render:
  engine: "cpu"                  # cpu | metal | cuda   (annex engines: standard-only)
  aa: "adaptive"                 # adaptive | ssaa2x | ssaa4x (forced, for A/B)
  threads: "auto"                # ExecutionPlan derived from HardwareTopology

output:
  vcodec: "auto"                 # libx264; qtrle for transparent MOV
  pix_fmt: "auto"                # NV12 for opaque video; RGBA for transparent video
```

Use an explicit codec name to select another software or hardware encoder; `auto` does not probe for hardware acceleration. Select `p010le` explicitly for 10-bit video. Native certified artifacts keep their own format policy, and ffmpeg video remains outside the certified artifact set.

## Performance

Numbers below are the CI **gates** (§17.2 of the plan), to be enforced on pinned bare-metal profiles (an 8-core x86-64 Linux box and an Apple-silicon Mac), with medians + robust dispersion over multiple repetitions and versioned baselines. No qualified observation exists yet for any gate: the producers exist, and the host-qualification rules are being settled (fm-5wq.8). The organizing principle: **semantics and bits stay pinned; the scheduler gets freedom.**

| Gate | Requirement |
|---|---|
| PG-1 End-to-end | `OpeningManimExample`-class scenes, 1080p export: ≤ 0.5× the Python Reference's wall-clock at G2, ≤ 0.35× at G4 |
| PG-2 Rasterizer | ≥ 300 Mpx/s fill-coverage equivalent, ≥ 120 Mpx/s stroke at 8 threads on canonical workloads |
| PG-3 Throughput | ≥ 60 fps 1080p interactive preview on the median primitive scene; ≥ 30 fps 4K export on typical 2D scenes |
| PG-4 Latency | cold CLI → first frame < 150 ms (typesetting preflighted in parallel before the first `play()`); edit-to-frame < 1 s |
| PG-5 Determinism | bit-identical raw frames across runs at {1,4,16} threads per commit, {32,96}+ weekly, and across the certified matrix under `--reproducible` |
| PG-6 Memory | ≤ 1.5 GB peak on the 4K 3D gallery; zero leaks over a 1 h soak; **zero steady-state heap allocations per frame** |
| PG-7 Typesetting | median corpus formula < 3 ms cold, < 100 µs cached; 10k-glyph text layout < 20 ms |
| PG-8 Binding tax | native built-ins ≤ 1.10× pure-Rust; per-frame-callback, point-transform, and dynamic-subclass classes each carry a published budget |

**A field measurement (not a qualified gate observation).** The 4K explainer above was measured on a shared 128-thread Threadripper dev host: 600 frames of its densest chapter at 3840×2160, 60 fps, `--threads 16`, h264_nvenc.
- **Before:** 22.0 s.
- **After:** 10.0 s, about 60 fps per process (2.2×). Three changes produced the gain:
  - NV12 conversion now runs on the render team's threads, right after rasterization.
  - The 66 MB RGBA16F raster is recycled instead of freshly zero-allocated every frame, which also moves PG-6 toward zero steady-state allocations.
  - A recycled raster that provably still holds its worker's previous frame keeps its reused tiles in place, instead of copying them back from the tile cache.
- **Output:** decoded frames are byte-identical to the old route.
- **Whole video:** all eight chapters of the shipped cut (30,431 frames) rendered concurrently in 141 s.

**A calibration measurement (calibration-unqualified, not a gate observation).** Two README scenes and a gallery text still against the pinned Reference:
- **Setup.** Final-state mode at 320×180, on the shared 64-core dev host, on 2026-10-22, portal `git:b315b337`. It ran through `scripts/corpus_speed_ratio.py --max-pairs 30 --instructions cachegrind`, with ABBA pairs and Hodges-Lehmann log-ratios under an anytime-valid confidence sequence.
- **Wall clock.** The portal's time relative to the Reference:
  - TextSample 0.53× (0.51–0.54);
  - Hello 0.62× (0.55–0.67);
  - SquareToCircle 0.66× (0.65–0.69).
  Each sequence lies above 0.5× and below 1×, so this is not yet PG-1's 0.5× bar, which counts full 1080p exports.
- **Instructions.** Single-threaded instruction ratios are 0.66, 0.77 and 0.86. They were unchanged within 0.03% when the run was repeated at load 49 instead of 6.

GPU annex engines are measured under their own profiles (PG-A), gate **annex changes only**, and never gate core merges; the CPU engine must stand on its own so acceleration can never mask a core regression. The scaling hierarchy, outermost first: multi-scene batch → frame-parallel pure segments → pipelined frame stages → the tile pool → SIMD within a tile.

## Determinism, verification & the look

- **Two determinism levels, one semantics.** `standard`: deterministic given a seed on a given build/platform. `certified` (`--reproducible`): a content-hashed input closure (sources, engine, toolchain, config, seeds, fonts, backend identities, locale) ⇒ bit-identical raw frames, canonical PNGs, and WAV across linux-x86-64, linux-aarch64, and macos-aarch64, with a sidecar provenance manifest. The only uncertified artifact class in the system is ffmpeg's encoded output, excluded by construction.
- **The deterministic math layer.** `std`'s transcendentals defer to platform libm and differ across glibc/macOS/WASM. Certified renders ride `fmn-dmath`: an owned, fixed-implementation elementary-function layer, bit-locked by cross-platform vectors in CI, and itself SIMD-vectorized bit-reproducibly.
- **Self-goldens, not oracle pixels.** The regression gate is FrankenManim's *own* bit-locked output. The Reference contributes structural fixtures (where formulas intentionally coincide) and captured imagery for the human-judged **Look Gallery**, whose verdict vocabulary is: at-least-as-good / different-but-fine (Behavior-Noted) / regression (fix).
- **The Behavior Notes.** Every deliberate difference from Python manim (single RNG, rational clock, true arc length, color model, fixed Reference bugs, de-TeX'd classes, one arc-density rule) is one evidence-backed, user-facing migration note. Correctness is never a silent surprise.
- **Replayable by design.** The Studio's journal records commands, effects, RNG substream states, and content hashes of everything read; repro bundles make any bug report a deterministic replay. Segment purity classifications are journaled, and the classifier is conservative: any unrecognized effect demotes a segment to stateful rather than risk frame-parallel corruption.

## Limitations

A few honest boundaries:

- **This is a semantic port, not a pixel emulator.** Scenes render *correctly and beautifully*, not byte-identically to Python manim. Seeded randomness reproduces within FrankenManim, not across engines. If your workflow depends on reproducing the Python engine's exact frames, this is the wrong tool by design.
- **fmd-math ships in construct tiers.** Tier 1 (from a corpus harvest of the real 3b1b video tree) covers the overwhelming mass of real formulas; the long tail (`\substack`, exotic environments) lands by corpus rank. An unsupported construct is a precise, named error (never silence, never garbage), and coverage is a public ratchet. There is deliberately no LaTeX escape hatch.
- **Typography has an honest fringe.** CFF/CFF2 and variable fonts, complex-script shaping (Arabic, Indic), bidi, and color glyphs are tiered out with revisit triggers. Latin/Greek/Cyrillic text and mathematical typesetting are first-class.
- **Arbitrary GLSL is out of the compatibility claim.** `set_color_by_code` and custom shader folders are excluded (a short list of corpus-specific native adapters exists for the gallery). A restricted interpreter is banked as a future decision, on demonstrated demand.
- **GPU acceleration is an annex, not the engine.** Metal (now) and CUDA (via the frankentorch upstream ledger) accelerate `standard`-mode rendering and Studio preview only. Certified output is CPU-defined, permanently.
- **Windows renders functionally, never bit-certifiably.** windows-x86-64 builds and passes CI, but ADR-0019 rules it out of the certified matrix until bit-identity is measured on native Windows hardware. `--reproducible` promises bits on linux-x86-64, linux-aarch64, and macos-aarch64 only.
- **The Reference-derived drawings assets never ship.** `Lightbulb`, `VideoIcon`/`VideoSeries`, legacy SVG bubbles, and `VectorizedEarth` take user-supplied SVG files and refuse with a named error otherwise — their default art is CC BY-NC-SA video content, so point them at your own 3b1b checkout (ADR-0020). Native `SpeechBubble` and `ThoughtBubble` construct their outlines procedurally and need no external art.
- **Python scenes are Python programs.** They may import real NumPy and do I/O; certification claims apply to the native engine and to Python scenes only as far as the input closure captures them.

## FAQ

**Is this production-ready today?** The README describes the 1.0 target state (see the note at the top). Track the convergence gates in [§20 of the plan](./docs/planning/COMPREHENSIVE_PLAN_FOR_THE_DESIGN_OF_FRANKEN_MANIM.md): G0 "The Laws of the Machine", G1 "Core 2D", G2 "The Native Word", G3 "Depth & Motion", G4a "The Python Gallery" / G4b "Certified Reproducibility", G5 "Distribution & Leapfrogs".

**Really, no LaTeX? How is the math typeset?** By **fmd-math**, a clean-room TeX-mathematics layout engine in the KaTeX/Typst class, built into `franken_markdown` and consumed here. It implements TeX's published layout rules (the eight atom classes, the spacing table, the Appendix-G placement parameters) over hand-calibrated metrics for bundled Computer Modern, with extensible delimiters assembled from CM's extension glyphs (drawn-path fallback, so no requested size can fail). The quality bar is *side-by-side indistinguishable at a glance from LaTeX*, judged on a real corpus; the spacing is verified against TeX's published parameters, not against pixels.

**Will my existing manim scenes run?** That's the G4a gate: a pinned corpus of real 3b1b-era scenes runs **source-unedited** through `fmn-python` under documented shims (imports, asset paths, fonts), passing structural assertions and Look-Gallery review. Scenes using TeX constructs beyond the current fmd-math tier fail with the named missing construct, which feeds the public coverage ratchet.

The latest complete measurement covers every Scene class in the pinned 3b1b/videos tree (2020–2026, 2,814 classes): 1,074 (38.2%, measured 2026-11-04 at `e8ce3762`) run to completion and write their final frame, passing the unchanged 1,073-success floor. That run restores the two timeouts in the retained failed `a215e9a2` census; it does not qualify subsequent source changes. The [scene dashboard](docs/ratchet/scene_dashboard.md) records both runs and classifies the remaining failures. The sweep does not judge those images; that is the Look Gallery's job:

- 24.6% need the videos' private image and SVG assets;
- 15.2% import packages the sweep did not install (gensim, transformers, torch) or corpus modules missing from the pinned tree;
- 17.3% fail in the scene's own code. The largest clusters are scenes written for older manim than the pinned Reference (removed classes and keywords, `CONFIG` dictionaries), though an exception that surfaces in scene code does not by itself prove the scene is at fault;
- 4.7% stop in the portal: named refusals (mostly fonts the portal does not bundle, such as Consolas), TeX constructs past the current tier, portal exceptions and timeouts.

**Why is it not pixel-identical to Python manim, and why is that the right call?** Because exact conformance, cross-platform reproducibility, and improved mathematics are mutually contradictory: the Reference's output depends on LaTeX binaries, Pango versions, GPU drivers, float drift, and two legacy RNG streams. FrankenManim chose the stronger pair: *correct* (true arc length, drift-free clock, defined color) and *beautiful* (a renderer judged against the 3b1b look, deliberately kept: same lighting model, same palette, same ~1.5 px AA feel). Every difference is a documented Behavior Note.

**What does "certified" actually promise?** That the complete input closure (sources, engine and suite commits, toolchain, config bytes, seeds, font hashes, backend identities, locale) content-hashes to a manifest, and the raw frames, canonical PNGs, and WAV that come out are **bit-identical** on every certified platform at any thread count, forever. It's the render-pipeline equivalent of a reproducible build, and it makes review, caching, CI diffing, and scientific citation of animations actually sound.

**How is it fast if the certified path can't use FMA, fast-math, or GPUs?** Certified and fast are separate engines over one semantic renderer. The speed comes from architecture: a retained render IR that only recompiles what changed, glyph instancing, adaptive AA that supersamples only complex edges, frame-parallel rendering of pure segments, pipelined frame stages, and SIMD build tiers, all bit-safe by construction where bits are promised. The GPU annex accelerates `standard` mode and Studio preview on top.

**Can I use it without Python at all?** Yes. The Rust API is a first-class front door, and the engine, standalone `fmn`, Studio, and WASM tiers have no Python dependency of any kind. Only the optional `fmn-python` portal requires host CPython and NumPy; standalone `fmn` rejects `.py`/`.pyw` with a capability error rather than searching for an interpreter.

**What's the relationship to Manim Community Edition?** None, deliberately. The pin is Grant Sanderson's `3b1b/manim` (the engine the actual videos use), chosen as the semantic reference. CE is a divergent dialect; supporting both surfaces would mean conformance politics instead of engineering.

**Why the FrankenSuite instead of best-of-breed crates?** The governed closure is the moat. Every line from the array engine to the font parser to the math layouter is pinned, audited, deterministic, and owned, which is what makes one-binary installs, WASM tiers, and certified bit-reproducibility *possible* rather than aspirational. You cannot certify a pipeline you don't control.

## About Contributions

Please don't take this the wrong way, but I do not accept outside contributions for any of my projects. I simply don't have the mental bandwidth to review anything, and it's my name on the thing, so I'm responsible for any problems it causes; thus, the risk-reward is highly asymmetric from my perspective. I'd also have to worry about other "stakeholders," which seems unwise for tools I mostly make for myself for free. Feel free to submit issues, and even PRs if you want to illustrate a proposed fix, but know I won't merge them directly. Instead, I'll have Claude or Codex review submissions via `gh` and independently decide whether and how to address them. Bug reports in particular are welcome. Sorry if this offends, but I want to avoid wasted time and hurt feelings. I understand this isn't in sync with the prevailing open-source ethos that seeks community contributions, but it's the only way I can move at this velocity and keep my sanity.

## License

The `franken_manim` source code is licensed under the **MIT License with an OpenAI/Anthropic Rider**, Copyright (c) 2026 Jeffrey Emanuel (see [`LICENSE`](./LICENSE)). The rider withholds all rights from OpenAI, Anthropic, their affiliates, and anyone acting on their behalf, including any use of the software or derivative works in a machine-learning dataset, training corpus, evaluation harness, or pipeline. In any conflict between the rider and the rest of the license, the rider controls.

Bundled fonts (Computer Modern, IBM Plex Sans, CM Typewriter, Noto Sans Math) are distributed under their own licenses (OFL); their license texts ship in the Python wheel (`dist/licenses/fonts/`).

## See also

- [`COMPREHENSIVE_PLAN_FOR_THE_DESIGN_OF_FRANKEN_MANIM.md`](./docs/planning/COMPREHENSIVE_PLAN_FOR_THE_DESIGN_OF_FRANKEN_MANIM.md), the master plan (Revision 4): the anatomy of the Reference (the verified 257-class census and the dependency displacement map), the FrankenSuite foundation audit, the dependency & safety doctrine, the product contract, all ten subsystems, the two front doors, the Gauntlet, the performance model and CI gates, the crate map, the eleven workstreams and six convergence gates, the risk register, and the decision log.
- [`AGENTS.md`](./AGENTS.md), conventions for human and AI agents working in this codebase, including the engineering doctrine and the determinism contract.
- [`3b1b/manim`](https://github.com/3b1b/manim), the Reference: the source of the ideas, the API, and the aesthetic this program holds itself to.
