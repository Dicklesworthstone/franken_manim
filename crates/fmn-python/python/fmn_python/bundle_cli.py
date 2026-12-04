"""Console entry for Python Scene -> code-free FMTL/1 export.

The shared parser validates resolution/FPS and destination syntax. Its existing
PNG format is used only to parse those common options, never as an output sink
or fallback. The only output acquired here is BundleExportSession.
"""
from __future__ import annotations

import contextlib
from functools import partial as _partial_call
import os
from pathlib import Path
import sys

from .bundle_export import (BundleExportSession, _validated_audio_options,
                            _validated_bundle_output_options, _validated_storage,
                            require_bundle_capability)
from .console_rendering import _tokens, _VALUE_FLAGS, _message, _MAX_SELECTED_SCENES, _output_paths, _single_destination
from .batch_cli import _emit_result
from .checkpoint_cli import CHECKPOINT_HELP, take_checkpoint_options
from .parallel_cli_options import take_parallel_options
from .batch_rendering import BatchRenderError, BatchRenderResult, _error_notes, _name_key, render_scenes
from .scene_loading import SceneSource, resolve_render_configuration
from .source_job_file import JOBS_FILE_FLAG, JOBS_FILE_HELP, load_source_jobs, take_jobs_file_options

BUNDLE_HELP = """Portable scene bundles:
  fmn-python [--robot] SOURCE.py [SCENE] --format fmtl
             [--bundle-camera] [--bundle-audio] [--resolution WIDTHxHEIGHT] [--fps FPS]
             [--bundle-storage recorded|compact]
             [--video_dir DIRECTORY | --output FILE.fmtl] [--file_name NAME]
  fmn-python [--robot] SOURCE.py SCENE1 SCENE2 --format fmtl
             [--bundle-camera] [--bundle-audio] [--bundle-storage recorded|compact]
             [--keep-going] [--video_dir DIRECTORY]
  fmn-python [--robot] SOURCE.py --write_all --format fmtl
             [--bundle-camera] [--bundle-audio] [--bundle-storage recorded|compact]
             [--keep-going] [--video_dir DIRECTORY]

Without --workers, setup/construct/tear_down runs once in the host interpreter.
With multiple named scenes or --write_all, --workers 1..64 runs each scene in a
fresh spawned interpreter. Discovery also runs in a disposable worker; authored
source never runs in the coordinator. --job-timeout SECONDS bounds discovery and
each scene job, including startup. --bundle-audio-threads controls each mixer
separately; --threads does not apply to recording capture. Receipts keep selected
order while progress follows completion order. Checkpoint/resume uses the parent
journal; worker count and timeout may change, capture/audio settings may not.
Captured frames become a bounded, code-free FMTL/1 artifact for standalone fmn/WASM.
--video_dir names a directory containing SCENE.fmtl for each selected scene
(default: media/videos/SOURCE). --output names an exact single-scene output;
--file_name changes its stem. Names run in
requested order; --write_all uses sorted locally declared names. All destinations
are checked before any constructor runs. A failed scene stops the batch unless
--keep-going is set; completed bundles remain valid. Interrupts always stop.
Publication never overwrites a destination. The default minor-0 bundle preserves
planar vectors/text at the default camera/light/background for native/WASM replay.
--bundle-camera records each captured view, lighting and background together with
3D/raster/vector geometry in a minor-1 bundle for the native fmn player. The
camera-less WASM player refuses this mode. Replay never executes scene code.
--bundle-audio mixes native WAV cues into a self-contained soundtrack,
including in camera bundles. Audio-aware replay needs neither source WAVs nor
scene code; picture-only consumers refuse rather than silently discarding sound.
--bundle-audio-ffmpeg explicitly permits compressed cues through the governed
decoder. It requires --bundle-audio; --ffmpeg_bin PATH selects its executable.
The decoder and its resource limits are frozen before each scene runs. No-cue
and native WAV scenes never locate or launch it. Decoded PCM travels inside the
bundle, with source and decoder details retained in its publication receipt.
Audio settings (require --bundle-audio; values are unsigned decimal unless noted):
  --bundle-audio-sample-rate RATE  1..384000 Hz; default 48000.
  --bundle-audio-channels COUNT    1..8; default 2. Surround requires a speaker mask.
  --bundle-audio-channel-mask MASK  Supported WAV speaker mask, decimal or 0x hex.
  --bundle-audio-threads COUNT     1..64 native mixer workers; default 1.
  --bundle-audio-max-bytes BYTES   8..268435456; default 67108864 (64 MiB).
The audio budget bounds per-scene audio work/storage; the complete bundle keeps
its separate 256 MiB limit. Compressed cues require --bundle-audio-ffmpeg;
partial playback and source certification remain explicit refusals.
Mono/stereo retains minor 2. Surround uses minor 4 and preserves speaker order.
Audio settings are bound into batch checkpoint identity. No-cue scenes retain
ordinary picture-only bundles, even when --bundle-audio is selected.
--bundle-storage compact stores the same observed frames in lossless minor-3
blocks. Every authored callback still runs during export; playback remains
code-free. Camera capture and native WAV soundtracks also support this mode.
The default recorded storage and its cumulative capture budget are unchanged.
Compact settings (unsigned decimal, require --bundle-storage compact):
  --bundle-max-retained-bytes BYTES       1..268435456; default 268435456.
  --bundle-max-snapshot-bytes BYTES       1..67108864; default 67108864.
  --bundle-max-snapshot-work-bytes BYTES  1..17179869184; default 17179869184.
Retained bytes include encoded blocks/tables and camera samples. Snapshot work
counts full canonical bytes for every captured frame, including unchanged ones;
the individual snapshot cap is enforced during encoding. The complete artifact
keeps its separate 256 MiB output cap. These caps apply independently to each
scene, including --workers and --jobs-file batches. Checkpoint/resume binds the
normalized storage choice and every compact budget; changed settings refuse
before scene execution. Matching completed bundles are hash-verified and reused.
Use the same --resolution for exact replay; camera bundles also record aspect.
"""

_ALLOWED = frozenset({"--format", "--resolution", "-r", "--fps", "--video_dir", "--output", "--file_name",
                      "-c", "--color", "--config_file", "--ffmpeg_bin"})
_ALLOWED_SWITCHES = frozenset({"-l", "--low_quality", "-m", "--medium_quality", "--hd", "--uhd", "-q", "--quiet"})


_AUDIO_VALUE_FLAGS = {
    "--bundle-audio-sample-rate": "audio_sample_rate",
    "--bundle-audio-channels": "audio_channels",
    "--bundle-audio-channel-mask": "audio_channel_mask",
    "--bundle-audio-threads": "audio_threads",
    "--bundle-audio-max-bytes": "max_audio_bytes",
}

_STORAGE_VALUE_FLAGS = {
    "--bundle-storage": "storage",
    "--bundle-max-retained-bytes": "max_retained_bytes",
    "--bundle-max-snapshot-bytes": "max_snapshot_bytes",
    "--bundle-max-snapshot-work-bytes": "max_snapshot_work_bytes",
}


def _take_capture_options(arguments):
    """Separate bundle-only arguments without mistaking option values for flags.

    Keep malformed values as data until try_bundle_cli owns error/robot output.
    A missing number must not consume a following --robot or --help switch.
    """
    remaining, switches, values, storage, transcoding = [], [], [], [], []
    index = 0
    while index < len(arguments):
        token = arguments[index]
        if token in _AUDIO_VALUE_FLAGS or token in _STORAGE_VALUE_FLAGS:
            value = arguments[index + 1] if index + 1 < len(arguments) else None
            if value is not None and value.startswith("--"):
                value = None
            destination = values if token in _AUDIO_VALUE_FLAGS else storage
            destination.append((token, value))
            index += 1 if value is None else 2
        elif token in _VALUE_FLAGS:
            remaining.extend(arguments[index:index + 2])
            index += 2
        elif token == "--bundle-audio" or token.startswith("--bundle-audio="):
            switches.append(None if token == "--bundle-audio" else token.split("=", 1)[1])
            index += 1
        elif token == "--bundle-audio-ffmpeg" or token.startswith("--bundle-audio-ffmpeg="):
            transcoding.append(None if token == "--bundle-audio-ffmpeg" else token.split("=", 1)[1])
            index += 1
        else:
            remaining.append(token)
            index += 1
    return remaining, switches, values, storage, transcoding


def _storage_configuration(values):
    mode, limits, seen = "recorded", {}, set()
    for flag, value in values:
        if flag in seen:
            raise ValueError(f"{flag} must not be repeated")
        seen.add(flag)
        key = _STORAGE_VALUE_FLAGS[flag]
        if key == "storage":
            if value not in ("recorded", "compact"):
                raise ValueError("--bundle-storage requires recorded or compact")
            mode = value
        else:
            if (value is None or not value.isascii() or not value.isdecimal()
                    or len(value) > 20):
                raise ValueError(f"{flag} requires an unsigned decimal integer")
            limits[key] = int(value)
    return mode, _validated_storage(mode, limits if limits else None)


def _audio_configuration(switches, values, transcoding=(), *, native=None):
    if len(switches) > 1:
        raise ValueError("--bundle-audio must not be repeated")
    if any(value is not None for value in switches):
        raise ValueError("--bundle-audio does not take a value")
    if len(transcoding) > 1:
        raise ValueError("--bundle-audio-ffmpeg must not be repeated")
    if any(value is not None for value in transcoding):
        raise ValueError("--bundle-audio-ffmpeg does not take a value")
    if (values or transcoding) and not switches:
        raise ValueError("bundle audio settings require --bundle-audio")
    options = {}
    for flag, value in values:
        key = _AUDIO_VALUE_FLAGS[flag]
        if key in options:
            raise ValueError(f"{flag} must not be repeated")
        hexadecimal = (key == "audio_channel_mask" and value is not None
                       and value.startswith(("0x", "0X")))
        digits = value[2:] if hexadecimal else value
        if (not digits or not digits.isascii() or len(digits) > (8 if hexadecimal else 10)
                or (any(char not in "0123456789abcdefABCDEF" for char in digits)
                    if hexadecimal else not digits.isdecimal())):
            suffix = " or 0x speaker mask" if key == "audio_channel_mask" else ""
            raise ValueError(f"{flag} requires an unsigned decimal integer{suffix}")
        options[key] = int(digits, 16 if hexadecimal else 10)
    if not switches:
        return {}
    rate, channels, workers, budget, decoder, mask = _validated_audio_options(
        audio=True, audio_ffmpeg=bool(transcoding), _native=native, **options)
    return {"audio_sample_rate": rate, "audio_channels": channels,
            "audio_threads": workers, "max_audio_bytes": budget,
            **({"audio_channel_mask": mask} if mask is not None else {}),
            **({"audio_ffmpeg": True} if decoder else {})}


def _bundle_options(arguments):
    """Recognize an actual format option, not 'fmtl' inside another value."""
    normalized, formats = [], []
    capture_flags = _AUDIO_VALUE_FLAGS.keys() | _STORAGE_VALUE_FLAGS.keys()
    value_flags = _VALUE_FLAGS | capture_flags | {JOBS_FILE_FLAG}
    index = 0
    while index < len(arguments):
        token = arguments[index]
        if token in value_flags:
            normalized.append(token)
            if (index + 1 < len(arguments) and not
                    (token in capture_flags and arguments[index + 1].startswith("--"))):
                value = arguments[index + 1]
                normalized.append(value)
                if token == "--format":
                    formats.append(value)
                index += 2
            else:
                index += 1
        elif token.startswith("--") and "=" in token:
            name, value = token.split("=", 1)
            if name in value_flags:
                normalized.extend((name, value))
                if name == "--format":
                    formats.append(value)
            else:
                normalized.append(token)
            index += 1
        else:
            normalized.append(token)
            index += 1
    return normalized, formats


def try_bundle_cli(native, arguments):
    from .cancellation import BatchDeadlineExceeded
    from .parallel_cli_options import emit_deadline_failure, start_batch_budget

    arguments, formats = _bundle_options(arguments)
    arguments, job_files = take_jobs_file_options(
        arguments, _VALUE_FLAGS | _AUDIO_VALUE_FLAGS.keys() | _STORAGE_VALUE_FLAGS.keys())
    arguments, audio_switches, audio_values, storage_values, transcoding = _take_capture_options(arguments)
    native_options, selectors, switches = _tokens(
        arguments, {"--robot", "--bundle-camera", "--write_all", "-a", "--keep-going"}
    )
    camera = "--bundle-camera" in switches
    audio = bool(audio_switches)
    if ("fmtl" not in formats and not camera and not audio and not audio_values
            and not storage_values and not transcoding):
        return None
    robot = "--robot" in switches
    if "--help" in switches or "-h" in switches:
        from .parallel_cli_options import PARALLEL_HELP
        text = BUNDLE_HELP + "\n" + CHECKPOINT_HELP + "\n" + JOBS_FILE_HELP + "\n" + PARALLEL_HELP
        return native._portal_cli_emit(0, "success", "help", text, robot, help=text)
    source = selected = destination = None
    session = report = None
    phase = "options"
    try:
        invocation_directory = Path.cwd()
        if len(formats) != 1 or formats[0] != "fmtl":
            raise ValueError("bundle export requires exactly one --format fmtl")
        if switches.count("--robot") > 1 or switches.count("--bundle-camera") > 1:
            raise ValueError("--robot and --bundle-camera must not be repeated")
        audio_options = _audio_configuration(audio_switches, audio_values, transcoding, native=native)
        storage, compact_limits = _storage_configuration(storage_values)
        write_all = switches.count("--write_all") + switches.count("-a")
        keep_going = switches.count("--keep-going")
        if write_all > 1 or keep_going > 1:
            raise ValueError("--write_all/-a and --keep-going must not be repeated")
        requested = selectors[1:]
        batch = bool(write_all or len(requested) > 1 or job_files)
        if write_all and requested:
            raise ValueError("--write_all/-a cannot be combined with explicit scene names")
        if keep_going and not batch:
            raise ValueError("--keep-going requires multiple scene names or --write_all")
        if len(requested) > _MAX_SELECTED_SCENES:
            raise ValueError(f"scene selection exceeds {_MAX_SELECTED_SCENES} names")
        if batch:
            keys = [_name_key(name) for name in requested]
            if len(set(keys)) != len(keys):
                raise ValueError("selected scene names collide; each output must be unique")
        native_options, parallel = take_parallel_options(native_options, _VALUE_FLAGS)
        cancellation = start_batch_budget(parallel)
        if parallel and not batch:
            raise ValueError("--workers requires multiple scene names or --write_all")
        source_jobs = None
        if job_files:
            if len(job_files) != 1 or not job_files[0]:
                raise ValueError("--jobs-file requires one path and must not be repeated")
            if not parallel:
                raise ValueError("--jobs-file requires --workers")
            if write_all or requested:
                raise ValueError("--jobs-file cannot combine with explicit scene names or --write_all")
            source_jobs = load_source_jobs(job_files[0], max_jobs=_MAX_SELECTED_SCENES)
        native_options, recovery = take_checkpoint_options(
            native_options, _VALUE_FLAGS, cancellation=cancellation)
        if "clip_checkpoint_dir" in recovery:
            raise ValueError("--clip-checkpoint-dir requires subdivided media output, not FMTL")
        if recovery and not batch:
            raise ValueError("checkpoint recovery requires multiple scene names or --write_all")
        # Refuse unsupported semantics before importing or constructing source.
        # Unsupported modes cannot be silently ignored by a bundle export.
        index = 0
        ffmpeg_requests = 0
        while index < len(native_options):
            token = native_options[index]
            if token in _VALUE_FLAGS:
                if token not in _ALLOWED:
                    raise native._CapabilityError(f"{token} does not apply to FMTL export")
                if token == "--ffmpeg_bin":
                    ffmpeg_requests += 1
                    if not audio_options.get("audio_ffmpeg"):
                        raise ValueError("--ffmpeg_bin requires --bundle-audio-ffmpeg for FMTL export")
                    if ffmpeg_requests > 1:
                        raise ValueError("--ffmpeg_bin must not be repeated")
                index += 2
            elif token in _ALLOWED_SWITCHES:
                index += 1
            else:
                raise native._CapabilityError(
                    f"{token} is not supported for full-scene FMTL export; use the PNG/video path"
                )
        require_bundle_capability(native, camera=camera, audio=audio, storage=storage,
                                  audio_ffmpeg=audio_options.get("audio_ffmpeg", False))
        parser_options = list(native_options)
        parser_options[parser_options.index("--format") + 1] = "png_sequence"
        # Only common syntax/config validation is delegated. Never render PNG.
        positionals, values, width, height, fps, _threads = native._portal_cli_render_arguments(
            (selectors[:1] if batch else selectors) + parser_options
        )
        decoder_options = _validated_bundle_output_options(
            None if values.get("ffmpeg_bin") is None else {"ffmpeg_bin": values["ffmpeg_bin"]},
            audio=audio, audio_ffmpeg=audio_options.get("audio_ffmpeg", False))
        configuration, width, height, fps = resolve_render_configuration(native, values, width, height, fps)
        if width * height > 16_777_216 or (fps is not None and not 1 <= fps <= 240):
            raise ValueError("bundle export requires at most 16M pixels and 1..240 FPS")
        source = str(Path(positionals[0]).resolve())
        selected = requested[0] if len(requested) == 1 else None
        values["format"] = "fmtl"
        default_root, destination = _output_paths(values, source, batch=batch)
        if batch and os.path.lexists(default_root) and not default_root.is_dir():
            phase = "start"
            raise NotADirectoryError(str(default_root))
        if destination is not None and os.path.lexists(destination):
            phase = "start"
            if not batch:
                raise FileExistsError(f"bundle destination already exists: {destination}")
            if not destination.is_dir():
                raise NotADirectoryError(str(destination))
        phase = "load"
        redirect = contextlib.redirect_stdout(sys.stderr) if robot else contextlib.nullcontext()
        if parallel:
            from .parallel_discovery import discovery_source

            loading = discovery_source(source, working_directory=invocation_directory,
                                       job_timeout=parallel.get("job_timeout"),
                                       **({"cancellation": cancellation} if cancellation is not None else {}),
                                       **({} if configuration is None else {"configuration": configuration}))
        else:
            loading = SceneSource(source, native.Scene, configuration=configuration,
                                  frame_resolution=(width, height))
        with redirect, loading as loaded:
            names = sorted(loaded.scenes)
            phase = "select"
            if batch:
                requested = source_jobs if source_jobs is not None else names if write_all else requested
                if not requested:
                    raise ValueError("no locally declared Scene classes found in " + source)
                if len(requested) > _MAX_SELECTED_SCENES:
                    raise ValueError(f"scene selection exceeds {_MAX_SELECTED_SCENES} names")
                selected_classes = ([job.scene for job in source_jobs] if source_jobs is not None else requested)
                missing = [name for name in selected_classes if name not in loaded.scenes]
                if missing:
                    raise ValueError("selected scenes were not declared by " + source + ": " + ", ".join(missing))
                destination = default_root if destination is None else destination
                phase = "batch"
                # The shared planner validates every destination before any
                # constructor. It also owns cancellation, no-clobber publication
                # and partial receipts. Parallel discovery yields names only,
                # never classes or native proxies imported by the coordinator.
                if parallel:
                    from .parallel_batch import render_source_scenes

                    render_batch = _partial_call(
                        render_source_scenes, source, scene_names=requested,
                        _expected_source_digest=loaded.source_digest,
                        _working_directory=invocation_directory, **parallel,
                        **({"cancellation": cancellation} if cancellation is not None else {}),
                    )
                    batch_args = (destination,)
                else:
                    render_batch = render_scenes
                    batch_args = ({name: loaded.scenes[name] for name in requested}, destination)
                report = render_batch(
                    *batch_args,
                    format="fmtl", resolution=(width, height), fps=fps,
                    bundle_camera=camera, continue_on_error=bool(keep_going),
                    **({"bundle_storage": "compact", "bundle_compact_limits": compact_limits}
                       if storage == "compact" else {}),
                    **({"bundle_audio": True, "bundle_audio_options": audio_options} if audio else {}),
                    **({"_output_options": decoder_options} if decoder_options else {}),
                    max_jobs=_MAX_SELECTED_SCENES, **recovery,
                    **({} if configuration is None else {"_configuration": configuration}),
                    on_result=None if values.get("quiet") else lambda outcome: print(
                        f"fmn-python: {outcome.name}: {outcome.status}: {outcome.destination}",
                        file=sys.stderr,
                    ),
                )
            else:
                if selected is None:
                    if len(names) != 1:
                        raise ValueError("select one Scene explicitly; discovered: " + (", ".join(names) or "none"))
                    selected = names[0]
                if selected not in loaded.scenes:
                    raise ValueError(f"scene {selected!r} was not declared by {source}")
                destination = _single_destination(default_root, destination, selected, values)
                phase = "start"
                if os.path.lexists(destination):
                    raise FileExistsError(f"bundle destination already exists: {destination}")
                phase = "construct"
                scene = loaded.scenes[selected]()
                phase = "start"
                session = BundleExportSession(
                    scene, destination, resolution=(width, height), fps=fps,
                    camera=camera, _native=native,
                    storage=storage, compact_limits=compact_limits,
                    **({"audio": True, **audio_options} if audio else {}),
                    **({"_output_options": decoder_options} if decoder_options else {}),
                )
                with session:
                    phase = "execute"
                    try:
                        scene.run()
                    except native.EndScene:
                        pass
                    phase = "finish"
                if session.result is None:
                    raise RuntimeError("bundle export returned without a publication receipt")
    except BatchRenderError as error:
        return _emit_result(native, error.result, robot, source, destination)
    except BaseException as error:
        if isinstance(error, BatchDeadlineExceeded):
            return emit_deadline_failure(native, error, robot, source=source,
                                         destination=destination, phase=phase)
        partial = getattr(error, "render_batch_result", None)
        if phase == "batch" and isinstance(partial, BatchRenderResult):
            if isinstance(error, (KeyboardInterrupt, SystemExit)):
                return _emit_result(native, partial, robot, source, destination,
                                    interrupted=True,
                                    interrupt_code=130 if isinstance(error, KeyboardInterrupt) else 5)
            return native._portal_cli_emit(
                6, "render", "render-batch-reporting-failed", _message(error), robot,
                source=source, destination=str(destination), batch=partial.as_dict(),
                notes=list(_error_notes(error)),
            )
        if isinstance(error, KeyboardInterrupt):
            code, identity = 130, "interrupted"
        elif isinstance(error, native._CapabilityError):
            code, identity = 4, "capability"
        elif (phase in {"options", "select", "batch"} and isinstance(error, (ValueError, TypeError))
              or phase == "options" and isinstance(error, OSError)):
            code, identity = 2, "usage"
        elif phase in {"start", "finish"} or (phase == "batch" and isinstance(error, OSError)):
            code, identity = 6, "render"
        else:
            code, identity = 5, "scene"
        return native._portal_cli_emit(
            code, identity, "bundle-export-failed", _message(error), robot,
            source=source, scene=selected, phase=phase, format="fmtl", exported=False,
            destination=None if destination is None else str(destination),
            artifact_published=session is not None and session.artifact_published,
            notes=list(_error_notes(error)),
        )
    if report is not None:
        if values.get("quiet") and not robot and report.ok:
            return 0
        return _emit_result(native, report, robot, source, destination)
    if values.get("quiet") and not robot:
        return 0
    receipt = session.result
    return native._portal_cli_emit(
        0, "success", "bundle-export", f"exported {receipt.frame_count} frames to {destination}", robot,
        source=source, scene=selected, format="fmtl", exported=True,
        destination=str(destination), frame_count=receipt.frame_count,
        bundle=receipt.as_dict(),
    )
