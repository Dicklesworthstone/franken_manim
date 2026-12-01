"""Run the actual CLI parser/session/batch owners against a fake native sink.

The sink below proves calls, ownership and failure ordering, not rasterization
or codec correctness. Real-extension output acceptance is a separate suite.
"""
from __future__ import annotations

import ast
import contextlib
from copy import deepcopy
import hashlib
import importlib
import io
import json
import os
from pathlib import Path
import sys
import tempfile
from types import ModuleType, SimpleNamespace
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
PACKAGE = "_fmn_console_protocol"
package = ModuleType(PACKAGE)
package.__path__ = [str(ROOT / "python/fmn_python")]


def _unexpected_native_namespace_initialization():
    raise AssertionError("console help must not initialize the native Studio runtime")


# Studio contributes help through a real module import. Its package helper is
# available, but using it would turn a parser protocol into native execution.
package._ensure_exclusive_manimlib_namespace = _unexpected_native_namespace_initialization
sys.modules[PACKAGE] = package
console = importlib.import_module(PACKAGE + ".console_rendering")


def native_fixture():
    native = ModuleType("manimlib")
    native.instances, native.events = [], []
    native.manim_config = {"camera": {"resolution": (1920, 1080), "fps": 30,
                                    "background_color": "#333333", "background_opacity": 1.0}}
    native.configuration = {"values": {
        **deepcopy(native.manim_config),
        "resolution_options": {"low": (854, 480), "med": (1280, 720), "high": (1920, 1080), "4k": (3840, 2160)},
        "directories": {"base": "", "subdirs": {"output": "videos", "raster_images": "images"}},
        "file_writer": {}, "scene": {},
    }, "overrides": {}, "explicit_overrides": {}, "warnings": []}
    native.config_documents = []

    def resolve_config(custom, explicit):
        # Protocol data returned by the typed native reader, not another YAML parser.
        native.config_documents.append((custom, explicit))
        return deepcopy(native.configuration)

    def resolve_color(value):
        colors = {"red": "#FF0000", "blue": "#0000FF", "#abc": "#AABBCC"}
        if value not in colors:
            raise ValueError("invalid color")
        return colors[value]

    native._resolved_portal_config = resolve_config
    native._portal_cli_color = resolve_color

    class EndScene(Exception):
        pass

    class CapabilityError(RuntimeError):
        pass

    class Scene:
        random_seed = 0
        start_error = finish_error = abort_error = None
        writer_options = {}
        default_camera_config = {}
        fail_provenance = False

        def __init__(self):
            native.events.append(("construct", type(self).__name__))
            native.instances.append(self)
            self.events = []
            self.frame = object()
            configured = (dict(native.manim_config["camera"])
                          if getattr(native, "_portal_cli_configuration", None) is not None else {})
            configured.update(self.default_camera_config)
            self.dimensions = tuple(configured.get("resolution", (12, 8)))
            background = configured.get("background_color", "#333333")
            self.camera = SimpleNamespace(
                frame=self.frame, fps=configured.get("fps", 30),
                background_rgba=[*[int(background[index:index + 2], 16) / 255 for index in (1, 3, 5)],
                                 configured.get("background_opacity", 1.0)],
                _core=SimpleNamespace(set_pixel_shape=self.set_pixel_shape),
                get_pixel_shape=lambda: self.dimensions,
            )
            self.file_writer = SimpleNamespace(**{
                **(native.manim_config.get("file_writer", {}) if configured else {}), **self.writer_options})
            self.active = self.published = False
            self._render_audio_inputs = []

        def set_pixel_shape(self, width, height):
            self.dimensions = width, height

        def _begin_native_output(self, *arguments):
            self.events.append("begin")
            if self.start_error is not None:
                raise self.start_error
            if self.active:
                raise RuntimeError("external generation already exists")
            self.arguments = arguments
            self.destination = Path(arguments[0])
            if self.destination.exists():
                raise FileExistsError(str(self.destination))
            self.active = True

        def _abort_render(self):
            self.events.append("abort")
            self.active = False
            if self.abort_error is not None:
                raise self.abort_error

        def _finish_render(self):
            self.events.append("finish")
            if self.finish_error is not None:
                raise self.finish_error
            assert self.camera.fps == self.arguments[4]
            assert self.dimensions == self.arguments[2:4]
            assert self.camera.frame is self.frame
            payload = b"fixture sink, NOT native rendered pixels"
            path = self.destination
            if self.arguments[1] == "png_sequence":
                path.mkdir(parents=True)
                path = path / "fixture.bin"
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(payload)
            self.active, self.published = False, True
            native.events.append(("published", type(self).__name__))
            return str(self.destination), 2, len(payload), hashlib.sha256(payload).hexdigest(), "fixture-only", self.arguments[5]

        @property
        def _render_invocations(self):
            if self.fail_provenance:
                raise RuntimeError("provenance unavailable")
            return [{"fixture": True}]

        def run(self):
            self.events.append("run")
            try:
                self.construct()
            finally:
                self.tear_down()

        def construct(self):
            pass

        def tear_down(self):
            self.events.append("tear_down")

    native.Scene, native.EndScene, native._CapabilityError = Scene, EndScene, CapabilityError
    # Extract exact production definitions, never a second flag parser.
    source = ROOT / "python/manimlib_bootstrap.py"
    wanted = {"_portal_cli_render_arguments", "_portal_cli_scene_types", "_portal_cli_emit"}
    nodes = [node for node in ast.parse(source.read_text()).body
             if isinstance(node, ast.FunctionDef) and node.name in wanted]
    if {node.name for node in nodes} != wanted:
        raise RuntimeError("production CLI definitions missing")
    g = vars(native)
    g["_sys"] = sys
    exec(compile(ast.Module(body=nodes, type_ignores=[]), str(source), "exec"), g)
    native._portal_cli_help = lambda: "native help"
    return native


class ConsoleRenderingProtocol(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="fmn-console-protocol-"))
        self.native = native_fixture()
        self.modules = patch.dict(sys.modules, {"manimlib": self.native})
        self.modules.start()
        self.addCleanup(self.modules.stop)
        self.cwd = Path.cwd()
        self.addCleanup(os.chdir, self.cwd)
        os.chdir(self.root)
        self.source = self.root / "scene.py"
        self.source.write_text("from manimlib import Scene\nclass Hello(Scene):\n    pass\n")

    def invoke(self, *arguments):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = console.try_render_cli(self.native, list(arguments))
        text = out.getvalue()
        report = json.loads(text) if text.startswith('{') else None
        return code, report, text, err.getvalue()

    def render(self, *extra):
        return self.invoke("--robot", str(self.source), "--resolution", "96x54", "--fps", "8", "--threads", "4", *extra)

    def config_file(self, text="camera:\n  fps: 24\n", name="selected.yml"):
        path = self.root / name
        path.write_text(text, encoding="utf-8")
        return path

    def test_configuration_is_live_before_import_and_restores_nested_identity(self):
        original = self.native.manim_config
        camera = original["camera"]
        saved = deepcopy(original)
        self.native.configuration["values"]["camera"].update(fps=24, background_color="#112233")
        self.native.configuration["overrides"] = {"authored": {"answer": 42}}
        self.source.write_text(
            "from manimlib import Scene, manim_config\n"
            "assert manim_config['camera']['fps'] == 24\n"
            "assert manim_config['authored']['answer'] == 42\n"
            "manim_config['camera']['background_color'] = '#ABCDEF'\n"
            "class Hello(Scene):\n"
            "    def construct(self):\n"
            "        assert self.camera.fps == 24\n"
            "        assert manim_config['camera']['background_color'] == '#ABCDEF'\n"
        )
        code, report, _, _ = self.invoke("--robot", str(self.source), "--config_file", str(self.config_file()))
        self.assertEqual(code, 0, report)
        self.assertEqual(report["fps"], 24)
        self.assertEqual(self.native.instances[0].camera.background_rgba[:3], [171 / 255, 205 / 255, 239 / 255])
        self.assertIs(self.native.manim_config, original)
        self.assertIs(original["camera"], camera)
        self.assertEqual(original, saved)
        self.assertNotIn("_portal_cli_configuration", vars(self.native))

    def test_camera_flags_without_a_config_file_are_visible_to_scene_source(self):
        cases = (
            (["--fps", "12"], (1920, 1080), 12, 1.0),
            (["-r", "64x48"], (64, 48), 30, 1.0),
            (["-l"], (854, 480), 30, 1.0),
            (["--transparent"], (1920, 1080), 30, 0.0),
            (["-l", "-r", "64x48", "--fps", "12", "-t"], (64, 48), 12, 0.0),
        )
        camera = self.native.manim_config["camera"]
        saved = dict(camera)
        for index, (flags, resolution, fps, opacity) in enumerate(cases):
            with self.subTest(flags=flags):
                expected = (resolution, fps, opacity)
                self.source.write_text(
                    "from manimlib import Scene, manim_config\n"
                    "camera = manim_config['camera']\n"
                    "at_import = (tuple(camera['resolution']), camera['fps'], camera['background_opacity'])\n"
                    "class Hello(Scene):\n"
                    "    def construct(self):\n"
                    f"        assert at_import == {expected!r}, at_import\n"
                    "        assert (self.camera.fps, self.camera.background_rgba[3]) == at_import[1:]\n"
                )
                code, report, _, _ = self.invoke("--robot", str(self.source), *flags, "--format", "png",
                                                  "--video_dir", f"camera{index}")
                self.assertEqual(code, 0, report)
                self.assertEqual((tuple(report["resolution"]), report["fps"]), (resolution, fps))
                self.assertIs(self.native.manim_config["camera"], camera)
                self.assertEqual(camera, saved)

    def test_configured_quality_and_fps_reach_output_and_explicit_values_win(self):
        self.native.configuration["values"]["camera"].update(resolution=(180, 100), fps=24)
        self.native.configuration["values"]["resolution_options"]["low"] = (60, 40)
        path = self.config_file()
        code, report, _, _ = self.invoke("--robot", str(self.source), "--config_file", str(path), "-l")
        self.assertEqual(code, 0, report)
        self.assertEqual((report["resolution"], report["fps"]), ([60, 40], 24))
        code, report, _, _ = self.render("--config_file", str(path), "-l", "--output", "explicit.y4m")
        self.assertEqual(code, 0, report)
        self.assertEqual((report["resolution"], report["fps"]), ([96, 54], 8))

    def test_custom_and_explicit_documents_use_the_native_layer_owner(self):
        custom = "camera:\n  background_color: '#112233'\n"
        explicit = "camera:\n  fps: 24\n"
        self.config_file(custom, "custom_config.yml")
        path = self.config_file(explicit)
        self.assertEqual(self.render("--config_file", str(path))[0], 0)
        self.assertEqual(self.native.config_documents, [(custom, explicit)])

    def test_css_color_is_applied_before_import_and_class_override_still_wins(self):
        self.source.write_text(
            "from manimlib import Scene, manim_config\n"
            "assert manim_config['camera']['background_color'] == '#FF0000'\n"
            "class Hello(Scene):\n"
            "    default_camera_config = dict(background_color='#0000FF')\n"
        )
        code, report, _, _ = self.render("-c", "red")
        self.assertEqual(code, 0, report)
        self.assertEqual(self.native.instances[0].camera.background_rgba, [0.0, 0.0, 1.0, 1.0])
        self.assertEqual(self.native.manim_config["camera"]["background_color"], "#333333")

    def test_color_transparency_and_named_batch_share_the_configuration_scope(self):
        self.source.write_text(
            "from manimlib import Scene, manim_config\n"
            "assert manim_config['camera']['background_color'] == '#AABBCC'\n"
            "class First(Scene): pass\nclass Second(Scene): pass\n"
        )
        code, report, _, _ = self.render("Second", "First", "--color", "#abc", "-t", "--format", "png")
        self.assertEqual(code, 0, report)
        self.assertEqual(len(self.native.instances), 2)
        for scene in self.native.instances:
            self.assertEqual(scene.camera.background_rgba, [170 / 255, 187 / 255, 204 / 255, 0.0])
        self.assertEqual(self.native.manim_config["camera"]["background_opacity"], 1.0)

    def test_configured_output_and_asset_directories_are_frozen_before_source_chdir(self):
        elsewhere = self.root / "elsewhere"
        elsewhere.mkdir()
        directories = {"base": "configured", "subdirs": {"output": "movies", "raster_images": "art"}}
        self.native.configuration["values"]["directories"] = deepcopy(directories)
        self.native.configuration["overrides"] = {"directories": directories}
        self.source.write_text(
            "from manimlib import Scene, manim_config\nimport os\n"
            f"assert manim_config['directories']['raster_images'] == {str(self.root / 'configured/art')!r}\n"
            f"os.chdir({str(elsewhere)!r})\nclass Hello(Scene): pass\n"
        )
        code, report, _, _ = self.render("--config_file", str(self.config_file()), "--format", "png")
        self.assertEqual(code, 0, report)
        self.assertEqual(Path(report["destination"]), self.root / "configured/movies/Hello.png")

    def test_configured_writer_executable_freezes_before_source_chdir(self):
        elsewhere = self.root / "elsewhere"
        elsewhere.mkdir()
        self.native.configuration["values"]["file_writer"] = {"ffmpeg_bin": "tools/decoder"}
        self.source.write_text(f"from manimlib import Scene\nimport os\nos.chdir({str(elsewhere)!r})\nclass Hello(Scene): pass\n")
        code, report, _, _ = self.render("--config_file", str(self.config_file()), "--format", "wav")
        self.assertEqual(code, 0, report)
        self.assertEqual(self.native.instances[0].file_writer.ffmpeg_bin, str(self.root / "tools/decoder"))

    def test_invalid_configuration_inputs_refuse_before_source_effects(self):
        self.source.write_text("raise AssertionError('must not execute source')\n")
        oversized = self.root / "oversized.yml"
        oversized.write_bytes(b"x" * (1024 * 1024 + 1))
        invalid_utf8 = self.root / "invalid.yml"
        invalid_utf8.write_bytes(b"\xff")
        paths = [self.root / "missing.yml", self.root, oversized, invalid_utf8]
        if hasattr(os, "mkfifo"):
            fifo = self.root / "pipe.yml"
            os.mkfifo(fifo)
            paths.append(fifo)
        for path in paths:
            with self.subTest(path=path):
                code, report, _, _ = self.render("--config_file", str(path))
                self.assertEqual(code, 2, report)
        self.assertEqual(self.native.instances, [])
        self.assertEqual(self.native.config_documents, [])

    def test_transparent_auto_pixel_format_reaches_native_negotiation(self):
        self.assertEqual(
            console._output_overrides({"format": "mov", "transparent": True, "pix_fmt": "auto"}),
            {"transparent": True, "pix_fmt": "auto"},
        )
        with self.assertRaisesRegex(ValueError, "rgba or bgra"):
            console._output_overrides({"format": "mov", "transparent": True, "pix_fmt": "nv12"})

    def test_invalid_color_and_unconnected_config_sections_refuse_before_source(self):
        self.source.write_text("raise AssertionError('must not execute source')\n")
        self.assertEqual(self.render("-c", "not-a-color")[0], 2)
        self.native.configuration["explicit_overrides"] = {"text": {"font_size": 80}}
        code, report, _, _ = self.render("--config_file", str(self.config_file("text:\n  font_size: 80\n")))
        self.assertEqual(code, 4, report)
        self.assertIn("text", report["message"])
        self.assertEqual(self.native.instances, [])

    def test_new_configuration_flags_refuse_unaudited_certification_before_source(self):
        self.source.write_text("raise AssertionError('must not execute source')\n")
        for options in (("-c", "red"), ("--config_file", "missing.yml")):
            with self.subTest(options=options):
                code, report, _, _ = self.render("--reproducible", *options)
                self.assertEqual(code, 4, report)
                self.assertIn("provenance", report["message"])
        self.assertEqual(self.native.config_documents, [])

    def test_option_looking_configuration_filename_remains_a_value(self):
        path = self.config_file(name="-s")
        code, report, _, _ = self.render("--config_file", path.name, "--format", "y4m")
        self.assertEqual(code, 0, report)
        self.assertEqual(report["format"], "y4m")

    def test_configuration_restores_when_authored_constructor_raises(self):
        original = deepcopy(self.native.manim_config)
        self.source.write_text(
            "from manimlib import Scene, manim_config\n"
            "class Hello(Scene):\n"
            "    def __init__(self):\n"
            "        manim_config['camera']['fps'] = 99\n"
            "        raise KeyboardInterrupt()\n"
        )
        code, _, _, _ = self.render("-c", "red")
        self.assertEqual(code, 130)
        self.assertEqual(self.native.manim_config, original)
        self.assertNotIn("_portal_cli_configuration", vars(self.native))

    def test_audio_decoder_path_reaches_wav_writer(self):
        code, report, _, _ = self.render("--format", "wav", "--ffmpeg_bin", "tools/decoder with spaces")
        self.assertEqual(code, 0)
        self.assertEqual(self.native.instances[0].file_writer.ffmpeg_bin,
                         str(self.root / "tools/decoder with spaces"))
        self.assertEqual(report["audio_inputs"], [])
        self.assertEqual(report["ffmpeg_invocations"], [{"fixture": True}])

    def test_video_codec_and_pixel_format_are_not_audio_decode_options(self):
        for option, value in (("--vcodec", "aac"), ("--pix_fmt", "rgba")):
            with self.subTest(option=option):
                code, report, _, _ = self.render("--format", "wav", option, value)
                self.assertEqual(code, 2)
                self.assertIn("require mp4 or mov", report["message"])
        self.assertEqual(self.native.instances, [])

    def test_single_uses_actual_session_and_native_finish_signature(self):
        code, report, _, _ = self.render()
        self.assertEqual(code, 0)
        self.assertEqual(report["kind"], "render")
        self.assertEqual(report["resolution"], [96, 54])
        self.assertEqual(report["fps"], 8)
        self.assertEqual(report["threads"], 4)
        scene = self.native.instances[0]
        self.assertEqual(scene.events, ["begin", "run", "tear_down", "finish"])
        self.assertNotIn("_fmn_owned_render_session", vars(scene))
        self.assertTrue(scene.published)

    def test_robot_stdout_contains_only_terminal_json(self):
        self.source.write_text("from manimlib import Scene\nprint('module output')\nclass Hello(Scene):\n    def construct(self):\n        print('scene output')\n    def tear_down(self):\n        print('teardown output')\n")
        code, report, out, err = self.render()
        self.assertEqual(code, 0)
        self.assertEqual(len(out.splitlines()), 1)
        self.assertTrue(report["rendered"])
        for text in ('module output', 'scene output', 'teardown output'):
            self.assertIn(text, err)
            self.assertNotIn(text, out)

    def test_end_scene_is_normal_completion(self):
        self.source.write_text("from manimlib import Scene, EndScene\nclass Hello(Scene):\n    def construct(self):\n        raise EndScene('done')\n")
        self.assertEqual(self.render()[0], 0)
        self.assertTrue(self.native.instances[0].published)

    def test_keyboard_interrupt_cancels_owned_generation(self):
        self.source.write_text("from manimlib import Scene\nclass Hello(Scene):\n    def construct(self):\n        raise KeyboardInterrupt()\n")
        code, report, _, _ = self.render()
        self.assertEqual(code, 130)
        self.assertEqual(report["phase"], "execute")
        scene = self.native.instances[0]
        self.assertEqual(scene.events.count("abort"), 1)
        self.assertFalse(scene.published)
        self.assertNotIn("_fmn_owned_render_session", vars(scene))

    def test_system_exit_cancels_and_never_reports_success(self):
        self.source.write_text("from manimlib import Scene\nclass Hello(Scene):\n    def construct(self):\n        raise SystemExit(0)\n")
        code, report, _, _ = self.render()
        self.assertEqual(code, 5)
        self.assertEqual(report["kind"], "render-interrupted")
        self.assertEqual(self.native.instances[0].events.count("abort"), 1)

    def test_execution_failure_cancels(self):
        self.source.write_text("from manimlib import Scene\nclass Hello(Scene):\n    def construct(self):\n        raise ValueError('authored failure')\n")
        code, report, _, _ = self.render()
        self.assertEqual(code, 5)
        self.assertIn("authored failure", report["message"])
        self.assertFalse(report["artifact_published"])
        self.assertEqual(self.native.instances[0].events[-1], "abort")

    def test_finish_failure_cancels(self):
        self.native.Scene.finish_error = RuntimeError("reel: finish failed")
        code, report, _, _ = self.render()
        self.assertEqual(code, 6)
        self.assertEqual(report["kind"], "render-finish-failed")
        self.assertEqual(self.native.instances[0].events.count("abort"), 1)

    def test_start_failure_does_not_cancel_unowned_generation(self):
        self.native.Scene.start_error = RuntimeError("other owner")
        code, report, _, _ = self.render()
        self.assertEqual(code, 6)
        self.assertEqual(report["phase"], "start")
        self.assertEqual(self.native.instances[0].events, ["begin"])

    def test_borrowed_session_owner_is_preserved(self):
        self.source.write_text("from manimlib import Scene\nclass Hello(Scene):\n    def __init__(self):\n        super().__init__()\n        self._fmn_owned_render_session = 'external'\n")
        self.assertEqual(self.render()[0], 6)
        scene = self.native.instances[0]
        self.assertEqual(scene._fmn_owned_render_session, 'external')
        self.assertEqual(scene.events, [])

    def test_constructor_failure_never_begins_output(self):
        self.source.write_text("from manimlib import Scene\nclass Hello(Scene):\n    def __init__(self):\n        super().__init__()\n        raise ValueError('constructor failed')\n")
        code, report, _, _ = self.render()
        self.assertEqual(code, 5)
        self.assertEqual(report["phase"], "construct")
        self.assertEqual(self.native.instances[0].events, [])

    def test_sibling_imports_available_at_load_and_lazy_construct(self):
        (self.root / "fmn_load_helper.py").write_text("value = 4\n")
        (self.root / "fmn_lazy_helper.py").write_text("value = 7\n")
        self.source.write_text("from manimlib import Scene\nimport fmn_load_helper\nclass Hello(Scene):\n    def construct(self):\n        import fmn_lazy_helper\n        assert fmn_load_helper.value + fmn_lazy_helper.value == 11\n")
        before = list(sys.path)
        self.assertEqual(self.render()[0], 0)
        self.assertEqual(sys.path, before)

    def test_source_cwd_change_does_not_move_output(self):
        elsewhere = self.root / "elsewhere"
        elsewhere.mkdir()
        self.source.write_text(f"from manimlib import Scene\nimport os\nos.chdir({str(elsewhere)!r})\nclass Hello(Scene):\n    pass\n")
        code, report, _, _ = self.render("--format", "png", "--output", "chosen.png")
        self.assertEqual(code, 0)
        self.assertEqual(Path(report["destination"]), self.root / "chosen.png")

    def test_unknown_writer_options_fail_before_native_start(self):
        # A video format has no route for gamma, so it refuses before native start. A still
        # image ignores it, as the Reference's save_final_image does (fm-l6p9).
        self.native.Scene.writer_options = {"gamma": 2.0}
        code, report, _, _ = self.render("--format", "y4m")
        self.assertEqual(code, 4)
        self.assertIn("gamma", report["message"])
        self.assertEqual(self.native.instances[0].events, [])
        code, report, _, _ = self.render("--format", "png")
        self.assertEqual(code, 0, report)

    def test_repeated_robot_rejected_before_source_load(self):
        self.source.write_text("raise AssertionError('must not load')\n")
        self.assertEqual(self.render("--robot")[0], 2)
        self.assertEqual(self.native.instances, [])

    def test_invalid_options_refuse_before_source(self):
        self.source.write_text("raise AssertionError('must not load')\n")
        for options, expected in ((["--format", "invalid"], 4), (["--reproducible"], 4),
                                  (["--fps", "0"], 2), (["--fps", str(1 << 32)], 2),
                                  (["--threads"], 2), (["--video_dir=\0bad"], 2)):
            with self.subTest(options=options):
                self.assertEqual(self.render(*options)[0], expected)

    def test_missing_scene_rejected_before_constructor(self):
        code, report, _, _ = self.render("Absent")
        self.assertEqual(code, 5)
        self.assertIn("Absent", report["message"])
        self.assertEqual(self.native.instances, [])

    def test_multiple_discovered_without_selection_still_requires_choice(self):
        self.source.write_text("from manimlib import Scene\nclass A(Scene): pass\nclass B(Scene): pass\n")
        self.assertEqual(self.render()[0], 5)
        self.assertEqual(self.native.instances, [])

    def test_control_commands_delegated_without_loading(self):
        for args in ([], ["--robot"], ["--version"], ["--list-scenes", "a.py"],
                     ["--construct-only", "a.py"], ["studio", "a.py"], ["--audit-parity"]):
            with self.subTest(args=args):
                self.assertIsNone(self.invoke(*args)[0])
        self.assertEqual(self.native.instances, [])

    def test_option_values_are_not_controls_or_robot_switches(self):
        code, report, _, _ = self.render("--video_dir", "--version", "--format", "png")
        self.assertEqual(code, 0)
        self.assertEqual(Path(report["destination"]), self.root / "--version/Hello.png")
        code, _, out, _ = self.invoke(str(self.source), "--video_dir", "--robot", "--format", "png")
        self.assertEqual(code, 0)
        self.assertFalse(out.startswith('{'))

    def test_wav_receipt_retains_sample_units(self):
        code, report, _, _ = self.render("--format", "wav")
        self.assertEqual(code, 0)
        self.assertEqual(report["sample_frames"], report["frame_count"])
        self.assertEqual(report["sample_rate"], 48000)
        self.assertEqual(report["channels"], 2)
        self.assertFalse(report["certified"])

    def test_postpublication_provenance_failure_reports_existing_artifact(self):
        self.native.Scene.fail_provenance = True
        code, report, _, _ = self.render("--format", "mp4")
        self.assertEqual(code, 6)
        self.assertTrue(report["artifact_published"])
        self.assertTrue(Path(report["destination"]).exists())
        self.assertTrue(report["notes"])
        self.assertNotIn("abort", self.native.instances[0].events)

    def test_secondary_abort_error_does_not_replace_primary(self):
        self.native.Scene.abort_error = RuntimeError("secondary cancellation failure")
        self.source.write_text("from manimlib import Scene\nclass Hello(Scene):\n    def construct(self):\n        raise ValueError('primary failure')\n")
        code, report, _, _ = self.render()
        self.assertEqual(code, 5)
        self.assertIn("primary failure", report["message"])
        self.assertIn("secondary cancellation failure", " ".join(report["notes"]))

    def test_unprintable_exception_has_bounded_receipt(self):
        self.source.write_text("from manimlib import Scene\nclass BadError(Exception):\n    def __str__(self): raise RuntimeError('broken formatter')\nclass Hello(Scene):\n    def construct(self): raise BadError()\n")
        code, report, _, _ = self.render()
        self.assertEqual(code, 5)
        self.assertIn("could not be formatted", report["message"])

    def test_existing_output_is_not_clobbered(self):
        existing = self.root / "kept.png"
        existing.write_bytes(b"keep me")
        self.assertEqual(self.render("--format", "png", "--output", str(existing))[0], 6)
        self.assertEqual(existing.read_bytes(), b"keep me")
        self.assertNotIn("abort", self.native.instances[0].events)

    def test_entrypoint_uses_session_instead_of_legacy_console_render(self):
        package._ensure_exclusive_manimlib_namespace = lambda: None
        package._ManimlibNamespaceCollision = type("Collision", (ImportError,), {})
        main = importlib.import_module(PACKAGE + ".__main__")
        self.native._native = self.native
        self.native._console_main = lambda: self.fail("legacy render path was called")
        with patch.object(sys, "argv", ["fmn-python", "--robot", str(self.source)]), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(main.main(), 0)
        self.assertTrue(self.native.instances[0].published)

    def test_entrypoint_does_not_steal_audit_spelling_from_output_value(self):
        package._ensure_exclusive_manimlib_namespace = lambda: None
        package._ManimlibNamespaceCollision = type("Collision", (ImportError,), {})
        main = importlib.import_module(PACKAGE + ".__main__")
        self.native._native = self.native
        self.native._console_main = lambda: self.fail("legacy path was called")
        argv = ["fmn-python", "--robot", str(self.source), "--video_dir", "--audit-parity", "--format", "png"]
        with patch.object(sys, "argv", argv), patch.object(main, "_emit_parity_audit", side_effect=AssertionError("audit was not requested")), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(main.main(), 0)

    def test_reference_write_and_gif_flags_reach_the_selected_native_sink(self):
        for index, (flags, format) in enumerate(((('-w',), 'mp4'), (('--write_file',), 'mp4'),
                                                (('-i',), 'gif'), (('--gif',), 'gif'),
                                                (('-w', '-t'), 'mov'), (('-i', '-t'), 'mov'))):
            with self.subTest(flags=flags):
                code, report, _, _ = self.render(*flags, '--video_dir', f'output{index}')
                self.assertEqual(code, 0, report)
                self.assertEqual(report['format'], format)
                self.assertEqual(Path(report['destination']), self.root / f'output{index}/Hello.{format}')
                self.assertEqual(self.native.instances[-1].arguments[1], format)

    def test_quality_presets_change_resolution_without_changing_scene_fps(self):
        for index, (flag, size) in enumerate((('-l', (854, 480)), ('--low_quality', (854, 480)),
                                             ('-m', (1280, 720)), ('--medium_quality', (1280, 720)),
                                             ('--hd', (1920, 1080)), ('--uhd', (3840, 2160)))):
            with self.subTest(flag=flag):
                code, report, _, _ = self.invoke('--robot', str(self.source), flag, '--format', 'png',
                                                 '--video_dir', f'quality{index}')
                self.assertEqual(code, 0, report)
                self.assertEqual(report['resolution'], list(size))
                self.assertEqual(report['fps'], 30)

    def test_resolution_override_and_reference_quality_precedence(self):
        parse = self.native._portal_cli_render_arguments
        for flags in (['--uhd', '-l'], ['-l', '--uhd']):
            self.assertEqual(parse(['scene.py', *flags])[2:5], (854, 480, None))
            self.assertEqual(parse(['scene.py', '-r', '160x90', *flags, '--fps', '24'])[2:5], (160, 90, 24))
        code, report, _, _ = self.invoke('--robot', str(self.source), '-r', '160x90', '--hd', '--fps', '24')
        self.assertEqual(code, 0, report)
        self.assertEqual((report['resolution'], report['fps']), ([160, 90], 24))

    def test_video_directory_and_explicit_filename_share_the_same_root(self):
        code, report, _, _ = self.render('--format', 'png', '--video_dir', 'out', '--file_name', 'Proof.png')
        self.assertEqual(code, 0, report)
        self.assertEqual(Path(report['destination']), self.root / 'out/Proof.png')
        code, report, _, _ = self.render('--video_dir', 'out', '--file_name', 'Frames')
        self.assertEqual(code, 0, report)
        self.assertEqual(Path(report['destination']), self.root / 'out/Frames/frames')

    def test_output_alias_keeps_option_looking_names_as_data(self):
        code, report, _, _ = self.render('--format', 'png', '--output', '-s')
        self.assertEqual(code, 0, report)
        self.assertEqual(Path(report['destination']), self.root / '-s')
        code, report, _, _ = self.render('--format', 'png', '--file_name', '--hd')
        self.assertEqual(code, 0, report)
        self.assertEqual(Path(report['destination']).name, '--hd.png')
        self.assertEqual(report['resolution'], [96, 54])

    def test_conflicting_destinations_and_unsafe_stems_refuse_before_source(self):
        self.source.write_text("raise AssertionError('must not load')\n")
        for flags in (('--output', 'a', '--video_dir', 'b'), ('--output', 'a', '--file_name', 'b'),
                      ('--file_name', '../escape'), ('--file_name', ''), ('--file_name', 'x/y'),
                      ('--file_name', 'x\\y'), ('--output', '\0bad'), ('--gif', '--format', 'wav')):
            with self.subTest(flags=flags):
                self.assertEqual(self.render(*flags)[0], 2)
        self.assertEqual(self.native.instances, [])

    def test_interactive_flags_have_named_capability_refusals(self):
        self.source.write_text("raise AssertionError('must not load')\n")
        for flags in (('-p',), ('--presenter_mode',), ('-f',), ('--full_screen',), ('-e', '12'), ('--embed=12',)):
            with self.subTest(flags=flags):
                code, report, _, _ = self.render(*flags)
                self.assertEqual(code, 4)
                self.assertIn('studio', report['message'])
        self.assertEqual(self.native.instances, [])

    def test_quiet_keeps_robot_receipts_and_authored_output(self):
        self.source.write_text("from manimlib import Scene\nclass Hello(Scene):\n    def construct(self): print('authored')\n")
        code, _, out, err = self.invoke(str(self.source), '-q', '--format', 'png', '--output', 'quiet.png')
        self.assertEqual(code, 0)
        self.assertEqual(out, 'authored\n')
        self.assertNotIn('fmn-python:', err)
        code, report, out, err = self.render('--quiet', '--format', 'png', '--output', 'robot.png')
        self.assertEqual(code, 0)
        self.assertTrue(report['rendered'])
        self.assertEqual(len(out.splitlines()), 1)
        self.assertIn('authored', err)



class RasterConfigurationProtocol(unittest.TestCase):
    """Real file-layer and source-scope owners with typed-reader protocol data."""

    def setUp(self):
        self.loading = importlib.import_module(PACKAGE + ".scene_loading")
        self.root = Path(tempfile.mkdtemp(prefix="fmn-aa-config-protocol-"))
        self.cwd = Path.cwd()
        self.addCleanup(os.chdir, self.cwd)
        os.chdir(self.root)
        self.native = ModuleType("manimlib")
        self.native.Scene = type("Scene", (), {})
        self.native.manim_config = {
            "camera": {"resolution": (64, 36), "fps": 8,
                       "background_color": "#333333", "background_opacity": 1.0},
        }
        self.configuration = {
            "values": {
                **deepcopy(self.native.manim_config),
                "resolution_options": {},
                "directories": {"base": "", "subdirs": {}},
                "file_writer": {}, "scene": {}, "text": {}, "tex": {}, "cache": {},
                "render": {"aa": "ssaa2x", "engine": "cpu", "threads": 99},
                "log_level": "INFO",
            },
            "overrides": {"render": {"aa": "ssaa2x", "engine": "cpu", "threads": 99}},
            "explicit_overrides": {"render": {"aa": "ssaa2x"}},
            "warnings": [],
        }
        self.native._resolved_portal_config = lambda *_documents: deepcopy(self.configuration)
        config_module = ModuleType("manimlib.config")
        config_module.manim_config = self.native.manim_config
        modules = patch.dict(sys.modules, {"manimlib": self.native, "manimlib.config": config_module})
        modules.start()
        self.addCleanup(modules.stop)
        self.config_path = self.root / "selected.yml"
        self.config_path.write_text("render:\n  aa: ssaa2x\n", encoding="utf-8")
        self.source = self.root / "scene.py"

    def resolved(self):
        configuration, width, height, fps = self.loading.resolve_render_configuration(
            self.native, {"config_file": str(self.config_path)}, 64, 36, 8,
        )
        self.assertEqual((width, height, fps), (64, 36, 8))
        return configuration

    def test_file_aa_is_live_before_import_and_restores_nested_identity(self):
        live = self.native.manim_config
        render = live["render"] = {"aa": "adaptive", "engine": "live-engine", "threads": 7}
        original = deepcopy(live)
        self.source.write_text(
            "from manimlib import Scene, manim_config\n"
            "AA_AT_IMPORT = manim_config['render']['aa']\n"
            "assert manim_config['render']['engine'] == 'live-engine'\n"
            "assert manim_config['render']['threads'] == 7\n"
            "class Configured(Scene): pass\n",
            encoding="utf-8",
        )
        with self.loading.SceneSource(
                self.source, self.native.Scene, configuration=self.resolved()) as source:
            self.assertEqual(source.module.AA_AT_IMPORT, "ssaa2x")
            self.assertIs(live["render"], render)
            render["aa"] = "ssaa4x"
        self.assertIs(self.native.manim_config, live)
        self.assertIs(live["render"], render)
        self.assertEqual(live, original)
        self.assertNotIn("_portal_cli_configuration", vars(self.native))

    def test_new_aa_section_is_removed_after_import_failure(self):
        self.source.write_text(
            "from manimlib import manim_config\n"
            "assert manim_config['render']['aa'] == 'ssaa2x'\n"
            "raise RuntimeError('AA import failure')\n",
            encoding="utf-8",
        )
        original = deepcopy(self.native.manim_config)
        with self.assertRaisesRegex(RuntimeError, "AA import failure"):
            with self.loading.SceneSource(
                    self.source, self.native.Scene, configuration=self.resolved()):
                pass
        self.assertEqual(self.native.manim_config, original)
        self.assertNotIn("render", self.native.manim_config)
        self.assertNotIn("_portal_cli_configuration", vars(self.native))

    def test_engine_and_thread_file_settings_still_refuse_before_source_effects(self):
        marker = self.root / "source-ran"
        self.source.write_text(
            "from pathlib import Path\n"
            f"Path({str(marker)!r}).write_text('ran')\n"
            "from manimlib import Scene\nclass Configured(Scene): pass\n",
            encoding="utf-8",
        )
        for name, value in (("engine", "cuda"), ("threads", 8)):
            with self.subTest(name=name):
                self.configuration["explicit_overrides"] = {"render": {name: value}}
                self.config_path.write_text(f"render:\n  {name}: {value}\n", encoding="utf-8")
                with self.assertRaisesRegex(RuntimeError, "render[.]" + name):
                    with self.loading.SceneSource(
                            self.source, self.native.Scene, configuration=self.resolved()):
                        pass
                self.assertFalse(marker.exists())

    def test_bootstrap_exposes_only_typed_aa_from_the_render_section(self):
        filename = ROOT / "python/manimlib_bootstrap.py"
        source = filename.read_text(encoding="utf-8")
        start = source.index("def _install_config_module():")
        end = source.index("\n_install_config_module()", start)
        owner = ast.parse(source[start:end]).body[0]
        nodes = [node for node in owner.body
                 if (isinstance(node, ast.ClassDef) and node.name == "_ConfigDict")
                 or (isinstance(node, ast.FunctionDef) and node.name == "initialize_manim_config")]
        self.assertEqual(len(nodes), 2)
        pinned = SimpleNamespace(
            sizes=SimpleNamespace(), key_bindings=SimpleNamespace(),
            vmobject=SimpleNamespace(), mobject=SimpleNamespace(), colors={},
        )
        namespace = {
            "_FMN_ROOT": self.native,
            "_pinned_manim_config": lambda: pinned,
            "_cwd_custom_config": lambda: self.config_path.read_text(encoding="utf-8"),
            "update_directory_config": lambda _config: None,
        }
        exec(compile(ast.Module(body=nodes, type_ignores=[]), str(filename), "exec"), namespace)
        configured = namespace["initialize_manim_config"]()
        self.assertEqual(configured["render"], {"aa": "ssaa2x"})


class TypographyConfigurationProtocol(unittest.TestCase):
    def test_character_cache_keys_include_scoped_typography_defaults(self):
        source = ROOT / "python/manimlib_bootstrap.py"
        wanted = {"_cache_char_with_typesetting_default", "char_to_cahced_mob", "_typesetting_default"}
        nodes = [node for node in ast.parse(source.read_text()).body
                 if isinstance(node, ast.FunctionDef) and node.name in wanted]
        self.assertEqual({node.name for node in nodes}, wanted)
        native = SimpleNamespace(manim_config={
            "text": {"font": "IBM Plex Sans"}, "tex": {"template": "basic"},
        })
        calls = []

        def constructor(kind, section, key):
            def construct(char, **options):
                item = SimpleNamespace(kind=kind, char=char, options=dict(options),
                                       default=native.manim_config[section][key])
                calls.append(item)
                return item
            return construct

        namespace = {"_FUNCTOOLS_LRU_CACHE": importlib.import_module("functools").lru_cache,
                     "_importlib": importlib, "_FMN_ROOT": native,
                     "Text": constructor("Text", "text", "font"),
                     "Tex": constructor("Tex", "tex", "template")}
        exec(compile(ast.Module(body=nodes, type_ignores=[]), str(source), "exec"), namespace)
        cached = namespace["char_to_cahced_mob"]
        first_text, first_tex = cached("x"), cached("i")
        self.assertIs(cached("x"), first_text)
        self.assertIs(cached("i"), first_tex)
        self.assertEqual(len(calls), 2)
        native.manim_config["text"]["font"] = "Computer Modern"
        native.manim_config["tex"]["template"] = "default"
        second_text, second_tex = cached("x"), cached("i")
        self.assertIsNot(second_text, first_text)
        self.assertIsNot(second_tex, first_tex)
        self.assertEqual((second_text.default, second_tex.default), ("Computer Modern", "default"))
        # Cache identity must include the selected defaults without replacing
        # the caller's empty constructor sentinels with explicit arguments.
        self.assertTrue(all(item.options == {} for item in calls))
        explicit_text = cached("x", font="IBM Plex Sans")
        explicit_tex = cached("i", template="basic")
        native.manim_config["text"]["font"] = "CM Typewriter"
        native.manim_config["tex"]["template"] = "basic"
        self.assertIs(cached("x", font="IBM Plex Sans"), explicit_text)
        self.assertIs(cached("i", template="basic"), explicit_tex)
        self.assertEqual(explicit_text.options, {"font": "IBM Plex Sans"})
        self.assertEqual(explicit_tex.options, {"template": "basic"})
        self.assertIsNot(cached.__wrapped__("x"), cached.__wrapped__("x"))
        self.assertEqual(cached.cache_parameters(), {"maxsize": 128, "typed": False})
        self.assertGreater(cached.cache_info().hits, 0)
        cached.cache_clear()
        self.assertEqual(cached.cache_info().currsize, 0)

if __name__ == "__main__":
    unittest.main()
