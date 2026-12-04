"""Lexer and real console-dispatch tests against a reduced native table.

These test the Python boundary, not native rendering. Process behavior is
covered independently by test_process_batch.py with real spawned interpreters.
"""
import ast
import contextlib
from copy import deepcopy
from functools import partial
import hashlib
import os
from pathlib import Path
import sys
import tempfile
import types
import unittest
from unittest.mock import patch

PYTHON = Path(__file__).resolve().parents[1] / "python"
sys.path.insert(0, str(PYTHON))
from fmn_python.batch_provenance import validate_batch_mode
from fmn_python.paired_output import validate_paired_mode
from fmn_python.subdivision_rendering import validate_subdivided_mode
from fmn_python.checkpoint_cli import CHECKPOINT_VALUES, take_checkpoint_options
from fmn_python.parallel_cli_options import PARALLEL_VALUES, take_parallel_options
from fmn_python.video_cli import VIDEO_VALUE_FLAGS, take_video_options
from fmn_python.console_rendering import _output_overrides, _output_paths, _single_destination
from fmn_python.scene_loading import resolve_render_configuration


class ParallelOptionsTests(unittest.TestCase):
    def test_space_and_inline_forms(self):
        self.assertEqual(take_parallel_options(["--workers", "4", "--job-timeout=1.5", "--robot"]),
                         (["--robot"], {"workers": 4, "job_timeout": 1.5}))
        self.assertEqual(take_parallel_options(["--workers=1"]), ([], {"workers": 1}))

    def test_preserves_legacy_values_that_look_like_parallel_flags(self):
        args = ["--video_dir", "--workers", "--workers=3", "--ffmpeg_bin", "--job-timeout=2"]
        self.assertEqual(take_parallel_options(args, {"--video_dir", "--ffmpeg_bin"}),
                         (["--video_dir", "--workers", "--ffmpeg_bin", "--job-timeout=2"], {"workers": 3}))

    def test_rejects_bad_repeated_and_missing_values(self):
        invalid = [["--workers"], ["--workers=0"], ["--workers=65"], ["--workers=-1"],
                   ["--workers=1.0"], ["--workers=true"], ["--workers=2", "--workers", "3"],
                   ["--job-timeout=1"], ["--workers=2", "--job-timeout=nan"],
                   ["--workers=2", "--job-timeout=inf"], ["--workers=2", "--job-timeout=0"],
                   ["--workers=2", "--job-timeout=1", "--job-timeout=2"]]
        for args in invalid:
            with self.subTest(args=args), self.assertRaises(ValueError):
                take_parallel_options(args)


class ConsoleParallelDispatchTests(unittest.TestCase):
    def setUp(self):
        self.cwd = Path.cwd()
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.source = self.root / "scenes.py"
        self.source.write_text("# stable source\n", encoding="utf-8")
        self.loads, self.calls, self.parsed, self.emitted = [], [], [], []
        self.chdir_on_load = False
        self.discovery_calls = []
        self.discovery_error = None
        self.effect_scopes = []
        case = self

        class Source:
            def __init__(self, path, scene_type, *, configuration=None, frame_resolution=None):
                self._source_bytes = {path: path.read_bytes()}
                self.sources = {path.name: path.read_bytes()}
                self.scenes = {"Second": type("Second", (), {}), "First": type("First", (), {})}
            def __enter__(self):
                case.loads.append(self)
                if case.chdir_on_load:
                    os.chdir(case.root)
                return self
            def __exit__(self, *args):
                return False

        class Result:
            def as_dict(self):
                return {"execution": "contract-test"}
        self.Result = Result

        def render(mode):
            def invoke(*args, **kwargs):
                case.calls.append((mode, args, kwargs))
                return Result()
            return invoke

        def parse(args):
            case.parsed.append(args)
            options = {"format": "png", "video_dir": str(case.root / "out"),
                       "reproducible": "--reproducible" in args}
            for flag, name in (("--format", "format"), ("--vcodec", "vcodec"),
                               ("--pix_fmt", "pix_fmt"), ("--ffmpeg_bin", "ffmpeg_bin"),
                               ("--config_file", "config_file"), ("-c", "color")):
                if flag in args:
                    options[name] = args[args.index(flag) + 1]
            threads = int(args[args.index("--threads") + 1]) if "--threads" in args else 8
            return [args[0]], options, 64, 48, 30, threads

        def emit(code, identity, kind, message, robot, **kwargs):
            case.emitted.append((code, identity, kind, message, robot, kwargs))
            return code

        def switch(args, name):
            return [value for value in args if value != name], name in args

        self.native = types.SimpleNamespace(Scene=object, _portal_cli_render_arguments=parse,
                                            _portal_cli_emit=emit, _portal_publish_manifest=lambda: None,
                                            _portal_prepare_recording_scene=lambda: None,
                                            _CameraCapture=types.SimpleNamespace(prepare_png=lambda: None))
        values = {"--threads", "--format", "--fps", "--resolution", "--video_dir", "--vcodec",
                  "--pix_fmt", "--ffmpeg_bin", "-n", "--config_file", "--color", "-c"} | PARALLEL_VALUES | CHECKPOINT_VALUES | VIDEO_VALUE_FLAGS
        self.g = {
            "__name__": "fmn_python._console_contract_test", "__package__": "fmn_python",
            "Any": object, "Path": Path, "os": os, "sys": sys, "contextlib": contextlib,
            "_partial_call": partial, "hashlib": hashlib,
            "_VALUE_FLAGS": values,
            "_CONTROL_FLAGS": {"--version", "--list-scenes", "--construct-only", "--audit-parity"},
            "_SELECTION_FLAGS": {"--robot", "--write_all", "-a", "--keep-going"},
            "_MAX_SELECTED_SCENES": 1024, "take_parallel_options": take_parallel_options,
            "take_video_options": take_video_options,
            "take_last_frame_option": lambda args, flags: switch(args, "--save-last-frame"),
            "take_subdivision_option": lambda args, flags: switch(args, "--subdivide"),
            "take_checkpoint_options": take_checkpoint_options,
            "take_playback_options": lambda args: (args, None, False),
            "select_still_format": lambda options, args, still: options,
            "_output_overrides": _output_overrides,
            "_output_paths": _output_paths, "_single_destination": _single_destination,
            "resolve_render_configuration": resolve_render_configuration,
            "_positive_integer": lambda value, name: value,
            "_name_key": lambda name: name.casefold(),
            "validate_batch_mode": validate_batch_mode,
            "validate_paired_mode": validate_paired_mode,
            "validate_subdivided_mode": validate_subdivided_mode,
            "_error_fields": lambda error: (type(error).__name__, str(error)),
            "_error_notes": lambda error: (), "_partial_output": lambda *args: {},
            "recording_effects": lambda enabled: (self.effect_scopes.append(enabled) or contextlib.nullcontext()),
            "SceneSource": Source, "render_scenes": render("sequential"),
            "BatchRenderResult": Result, "BatchRenderError": type("BatchError", (Exception,), {}),
            "_emit_result": lambda native, report, robot, source, destination, **kwargs:
                emit(0, "success", "render-batch", "done", robot, batch=report.as_dict()),
        }
        tree = ast.parse((PYTHON / "fmn_python/console_rendering.py").read_text())
        tree.body = [node for node in tree.body if isinstance(node, ast.FunctionDef)
                     and node.name in {"_tokens", "_message", "try_render_cli"}]
        exec(compile(tree, "console_rendering.py", "exec"), self.g)  # ubs:ignore -- three functions parsed from this repository's console_rendering.py; no external input
        self.parallel = types.ModuleType("fmn_python.parallel_batch")
        self.parallel.render_source_scenes = render("parallel")
        discovery = types.ModuleType("fmn_python.parallel_discovery")
        @contextlib.contextmanager
        def discover(path, **options):
            case.discovery_calls.append((path, options))
            if case.discovery_error is not None:
                raise case.discovery_error
            yield types.SimpleNamespace(
                scenes=("First", "Second"),
                source_digest=hashlib.sha256(path.read_bytes()).hexdigest(),
            )
        discovery.discovery_source = discover
        self.modules = patch.dict(sys.modules, {
            "fmn_python.parallel_batch": self.parallel,
            "fmn_python.parallel_discovery": discovery,
        })
        self.modules.start()

    def tearDown(self):
        self.modules.stop()
        os.chdir(self.cwd)
        self.temp.cleanup()

    def run_cli(self, *args):
        return self.g["try_render_cli"](self.native, [str(self.source), *args])

    def test_discovery_and_render_jobs_receive_the_same_frozen_configuration(self):
        config = {"values": {"camera": {"resolution": [120, 80], "fps": 24,
                                         "background_color": "#333333", "background_opacity": 1.0},
                              "resolution_options": {},
                              "directories": {"base": "", "subdirs": {"output": "videos"}},
                              "file_writer": {}},
                  "overrides": {}, "explicit_overrides": {}, "warnings": []}
        path = self.root / "selected.yml"
        path.write_text("camera:\n  fps: 24\n")
        documents = []
        def resolve(custom, explicit):
            documents.append((custom, explicit))
            return deepcopy(config)
        self.native._resolved_portal_config = resolve
        self.native._portal_cli_color = lambda color: "#FF0000"
        code = self.run_cli("--write_all", "--workers", "2", "--config_file", str(path), "-c", "red")
        self.assertEqual(code, 0, self.emitted)
        self.assertEqual(documents, [(None, "camera:\n  fps: 24\n")])
        discovery = self.discovery_calls[0][1]["configuration"]
        rendered = self.calls[0][2]["_configuration"]
        self.assertEqual(discovery, rendered)
        self.assertEqual(rendered["values"]["camera"]["background_color"], "#FF0000")
        self.assertEqual(self.calls[0][2]["resolution"], (120, 80))
        config["values"]["camera"]["background_color"] = "#0000FF"
        path.write_text("camera:\n  fps: 60\n")
        self.assertEqual(rendered["values"]["camera"]["background_color"], "#FF0000")

    def test_write_all_selects_parallel_and_preserves_native_output_options(self):
        code = self.run_cli("--write_all", "--workers", "2", "--robot", "--keep-going",
                            "--format", "mp4", "--vcodec", "libx264", "--pix_fmt", "rgba",
                            "--ffmpeg-timeout=37", "--ffmpeg-max-log-bytes", "131072",
                            "--ffmpeg-max-artifact-bytes=1048576", "--ffmpeg-max-input-bytes=2097152")
        self.assertEqual(code, 0)
        mode, args, options = self.calls[0]
        self.assertEqual(mode, "parallel")
        self.assertEqual(options["scene_names"], ["First", "Second"])
        self.assertEqual(options["workers"], 2)
        self.assertEqual(options["threads"], 1)
        self.assertEqual(options["_output_options"], {
            "vcodec": "libx264", "pix_fmt": "rgba", "ffmpeg_timeout": 37,
            "ffmpeg_max_log_bytes": 131072, "ffmpeg_max_artifact_bytes": 1048576,
            "ffmpeg_max_input_bytes": 2097152,
        })
        self.assertTrue(options["continue_on_error"])
        self.assertNotIn("--workers", self.parsed[0])
        self.assertEqual(args, (self.source, self.root / "out"))

    def test_named_order_explicit_threads_and_timeout_survive_dispatch(self):
        self.assertEqual(self.run_cli("Second", "First", "--workers=3", "--threads", "4",
                                     "--job-timeout=20"), 0)
        options = self.calls[0][2]
        self.assertEqual(options["scene_names"], ["Second", "First"])
        self.assertEqual((options["threads"], options["job_timeout"]), (4, 20.0))

    def test_default_sequential_path_is_unchanged(self):
        self.assertEqual(self.run_cli("--write_all"), 0)
        mode, args, options = self.calls[0]
        self.assertEqual(mode, "sequential")
        self.assertEqual(list(args[0]), ["First", "Second"])
        self.assertEqual(options["threads"], 8)
        self.assertNotIn("workers", options)

    def test_incompatible_modes_refuse_before_source_load(self):
        for flags in (("--format", "gif"), ("--format", "png_sequence", "--subdivide"),
                      ("--format", "png_sequence", "--save-last-frame"),
                      ("--checkpoint", "progress.json", "--resume-key", "inputs")):
            with self.subTest(flags=flags):
                self.assertEqual(self.run_cli("--write_all", "--workers=2", "--reproducible", *flags), 4)
                self.assertFalse(self.loads)
                self.assertFalse(self.calls)

    def test_certification_uses_worker_sources_and_keeps_coordinator_outside_effect_audit(self):
        self.assertEqual(self.run_cli("Second", "First", "--workers=2", "--reproducible"), 0)
        mode, _, options = self.calls[0]
        self.assertEqual(mode, "parallel")
        self.assertIs(options["reproducible"], True)
        self.assertNotIn("sources", options, "discovery has names, not render compilation bytes")
        self.assertEqual(self.effect_scopes, [False])
        self.assertFalse(self.loads)
        self.assertEqual(len(self.discovery_calls), 1)

    def test_sequential_certification_still_uses_live_source_provider_and_import_scope(self):
        self.assertEqual(self.run_cli("--write_all", "--reproducible"), 0)
        mode, _, options = self.calls[0]
        self.assertEqual(mode, "sequential")
        self.assertIs(options["reproducible"], True)
        self.assertEqual(options["sources"](), {"scenes.py": b"# stable source\n"})
        self.assertEqual(self.effect_scopes, [True])
        self.assertEqual(len(self.loads), 1)
        self.assertFalse(self.discovery_calls)

    def test_parallel_output_modes_reach_the_shared_worker_owner(self):
        self.assertEqual(self.run_cli("Second", "First", "--workers=2", "--format", "gif",
                                     "--subdivide", "--save-last-frame"), 0)
        mode, _, options = self.calls[0]
        self.assertEqual(mode, "parallel")
        self.assertIs(options["subdivide"], True)
        self.assertIs(options["save_last_frame"], True)
        self.assertEqual(options["scene_names"], ["Second", "First"])
        self.assertFalse(self.loads)

    def test_parallel_and_sequential_subdivided_collection_recovery_are_admitted(self):
        # Both front doors delegate complete collection recovery, final PNGs
        # included, to the same journal and receipt verifier.
        flags = ("--write_all", "--workers=2", "--format", "gif", "--save-last-frame",
                 "--checkpoint", str(self.root / "pair.json"), "--resume-key", "inputs", "--resume")
        self.assertEqual(self.run_cli(*flags), 0)
        self.assertIs(self.calls[0][2]["save_last_frame"], True)
        self.assertIs(self.calls[0][2]["resume"], True)
        self.calls.clear()
        self.discovery_calls.clear()
        self.assertEqual(self.run_cli(*flags, "--subdivide"), 0)
        job = self.calls[0][2]
        self.assertEqual((job["subdivide"], job["save_last_frame"], job["resume"]), (True, True, True))
        self.assertEqual(Path(job["checkpoint"]), self.root / "pair.json")
        self.calls.clear()
        self.discovery_calls.clear()
        sequential = [flag for flag in flags if flag != "--workers=2"]
        self.assertEqual(self.run_cli(*sequential, "--subdivide"), 0)
        mode, _, options = self.calls[0]
        self.assertEqual(mode, "sequential")
        self.assertEqual((options["subdivide"], options["save_last_frame"], options["resume"]),
                         (True, True, True))
        self.assertEqual(Path(options["checkpoint"]), self.root / "pair.json")
        self.assertEqual(len(self.loads), 1)
        self.assertFalse(self.discovery_calls)

    def test_single_scene_and_invalid_workers_refuse_before_source_load(self):
        self.assertEqual(self.run_cli("First", "--workers=2"), 2)
        self.assertEqual(self.run_cli("--write_all", "--workers=65"), 2)
        self.assertFalse(self.loads)

    def test_discovery_cannot_change_worker_starting_directory_or_source_identity(self):
        self.chdir_on_load = True
        self.assertEqual(self.run_cli("-a", "--workers=2"), 0)
        options = self.calls[0][2]
        self.assertEqual(options["_working_directory"], self.cwd)
        self.assertEqual(options["_expected_source_digest"], hashlib.sha256(b"# stable source\n").hexdigest())

    def test_parallel_discovery_is_isolated_and_receives_the_timeout(self):
        self.assertEqual(self.run_cli("-a", "--workers=2", "--job-timeout=5"), 0)
        self.assertFalse(self.loads)
        self.assertEqual(self.discovery_calls, [(self.source, {
            "working_directory": self.cwd, "job_timeout": 5.0,
        })])

    def test_discovery_failure_never_admits_render_jobs(self):
        self.discovery_error = RuntimeError("discovery worker crashed")
        self.assertEqual(self.run_cli("-a", "--workers=2", "--robot"), 5)
        self.assertFalse(self.loads)
        self.assertFalse(self.calls)
        self.assertEqual(self.emitted[-1][2], "scene-load-failed")
        self.assertIn("discovery worker crashed", self.emitted[-1][3])

    def test_parallel_recovery_uses_existing_parser_and_forwards_frozen_options(self):
        checkpoint = self.root / "progress.json"
        self.assertEqual(self.run_cli("--write_all", "--workers=2", "--robot", "--checkpoint",
                                     str(checkpoint), "--resume-key", "assets-v1", "--resume"), 0)
        mode, _, options = self.calls[0]
        self.assertEqual(mode, "parallel")
        self.assertEqual(options["checkpoint"], checkpoint)
        self.assertEqual(options["resume_key"], "assets-v1")
        self.assertIs(options["resume"], True)
        self.assertEqual((options["workers"], options["threads"]), (2, 1))
        for token in ("--workers=2", "--checkpoint", "--resume-key", "--resume", "assets-v1", str(checkpoint)):
            self.assertNotIn(token, self.parsed[0])

    def test_checkpoint_input_is_snapshotted_before_discovery_and_forwarded_unchanged(self):
        import fmn_python.batch_checkpoint as checkpoints
        os.chdir(self.root)
        data = self.root / "--workers"
        data.write_bytes(b"original data")
        snapshots = []
        freeze = checkpoints._checkpoint_inputs

        def capture(value, **options):
            snapshot = freeze(value, **options)
            snapshots.append(snapshot)
            return snapshot

        discovery = sys.modules["fmn_python.parallel_discovery"]
        discover = discovery.discovery_source

        @contextlib.contextmanager
        def edit_during_discovery(*args, **options):
            with discover(*args, **options) as loaded:
                data.write_bytes(b"changed data!")
                yield loaded

        with patch.object(checkpoints, "_checkpoint_inputs", side_effect=capture), \
                patch.object(discovery, "discovery_source", edit_during_discovery):
            self.assertEqual(self.run_cli(
                "--write_all", "--workers=2", "--checkpoint", "progress.json",
                "--resume-key", "inputs", "--checkpoint-input", "--workers"), 0)
        mode, _, options = self.calls[0]
        self.assertEqual(mode, "parallel")
        self.assertIs(options["checkpoint_inputs"], snapshots[0])
        manifest = snapshots[0].as_manifest()
        self.assertEqual(len(manifest), 1)
        self.assertEqual({key: manifest[0][key] for key in ("path", "bytes", "sha256")}, {
            "path": str(data), "bytes": len(b"original data"),
            "sha256": hashlib.sha256(b"original data").hexdigest(),
        })
        with self.assertRaisesRegex(ValueError, "checkpoint input"):
            snapshots[0].verify()
        self.assertNotIn("--checkpoint-input", self.parsed[0])
        self.assertFalse(self.loads)

    def test_checkpoint_input_deadline_is_reported_before_discovery(self):
        from fmn_python.cancellation import CancellationToken
        with patch("fmn_python.cancellation.monotonic", return_value=0):
            token = CancellationToken(timeout=1)
        with patch("fmn_python.cancellation.monotonic", return_value=2), \
                patch("fmn_python.parallel_cli_options.start_batch_budget", return_value=token):
            self.assertEqual(self.run_cli(
                "--write_all", "--workers=2", "--batch-timeout=1", "--robot",
                "--checkpoint", "progress.json", "--resume-key", "inputs",
                "--checkpoint-input", str(self.source)), 6)
        self.assertEqual(self.emitted[-1][2], "batch-deadline-exceeded")
        self.assertEqual(self.emitted[-1][5]["phase"], "options")
        self.assertFalse(self.loads)
        self.assertFalse(self.discovery_calls)
        self.assertFalse(self.calls)

    def test_missing_checkpoint_input_prevents_parallel_discovery(self):
        self.assertEqual(self.run_cli(
            "--write_all", "--workers=2", "--checkpoint", "progress.json",
            "--resume-key", "inputs", "--checkpoint-input", str(self.root / "absent.dat")), 2)
        self.assertFalse(self.loads)
        self.assertFalse(self.discovery_calls)
        self.assertFalse(self.calls)

    def test_incomplete_and_repeated_recovery_flags_refuse_before_loading(self):
        cases = [("--resume",), ("--checkpoint", "progress.json"), ("--resume-key", "inputs"),
                 ("--checkpoint",),
                 ("--checkpoint", "a.json", "--resume-key", "inputs", "--resume", "--resume"),
                 ("--checkpoint", "a.json", "--checkpoint", "b.json", "--resume-key", "inputs")]
        for flags in cases:
            with self.subTest(flags=flags):
                self.assertEqual(self.run_cli("--write_all", "--workers=2", *flags), 2)
                self.assertFalse(self.loads)
                self.assertFalse(self.calls)

    def test_recovery_values_resembling_parallel_flags_are_not_consumed(self):
        self.assertEqual(self.run_cli("--write_all", "--checkpoint", "--workers",
                                     "--resume-key", "--workers=7", "--workers=2"), 0)
        options = self.calls[0][2]
        self.assertEqual(options["checkpoint"], self.cwd / "--workers")
        self.assertEqual(options["resume_key"], "--workers=7")
        self.assertEqual(options["workers"], 2)
        self.assertIs(options["resume"], False)

    def test_checkpoint_path_stays_bound_before_discovery_changes_cwd(self):
        self.chdir_on_load = True
        self.assertEqual(self.run_cli("--write_all", "--workers=2", "--checkpoint", "progress.json",
                                     "--resume-key", "inputs"), 0)
        options = self.calls[0][2]
        self.assertEqual(options["checkpoint"], self.cwd / "progress.json")
        self.assertEqual(options["_working_directory"], self.cwd)
        self.assertEqual(Path.cwd(), self.cwd)
        self.assertFalse(self.loads)

    def test_sequential_recovery_keeps_its_original_dispatch(self):
        checkpoint = self.root / "sequential.json"
        self.assertEqual(self.run_cli("Second", "First", "--checkpoint", str(checkpoint),
                                     "--resume-key", "inputs", "--resume"), 0)
        mode, args, options = self.calls[0]
        self.assertEqual(mode, "sequential")
        self.assertEqual(list(args[0]), ["Second", "First"])
        self.assertEqual(options["checkpoint"], checkpoint)
        self.assertEqual(options["resume_key"], "inputs")
        self.assertIs(options["resume"], True)
        self.assertEqual(options["threads"], 8)
        self.assertNotIn("workers", options)


if __name__ == "__main__":
    unittest.main()
