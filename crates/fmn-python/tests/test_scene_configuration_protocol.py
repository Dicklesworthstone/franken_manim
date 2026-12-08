"""Execute the installed Scene initializer and source scope without a wheel.

Camera/storage doubles stand only at the native boundary. Configuration reads,
recursive merges, source imports and initializer dispatch use production code.
The native camera_configuration suite separately checks native objects/pixels.
"""
from __future__ import annotations

import ast
from copy import deepcopy
import itertools
from pathlib import Path
import sys
import tempfile
from types import ModuleType, SimpleNamespace
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "python"))
from fmn_python.camera_lifecycle import install_scene_camera_configuration
from fmn_python.scene_loading import SceneSource, resolve_render_configuration

BOOTSTRAP = ROOT / "python" / "manimlib_bootstrap.py"
TREE = ast.parse(BOOTSTRAP.read_text())


def native_boundary():
    native = ModuleType("manimlib")
    native.__path__ = []

    class Scene:
        random_seed = None
        default_camera_config = {}
        default_file_writer_config = {}
        default_frame_orientation = (0, 0, 0)
        default_wait_time = 1.0
        pan_sensitivity = scroll_sensitivity = 1.0
        drag_to_pan = False
        max_num_saved_states = 50

        @property
        def camera(self):
            """Capture is deliberately lazy."""
            raise AssertionError("the adapter must own this property")

    class Frame:
        def __init__(self, **config):
            self.config = config

        def reorient(self, *orientation):
            self.orientation = orientation

        def make_orientation_default(self):
            self.default_orientation = self.orientation

    def add(scene, frame):
        scene.mobjects = [frame]

    def prepare_scene_clock(scene, fps):
        if hasattr(scene, "frame") or getattr(scene, "mobjects", ()):
            raise AssertionError("clock preparation must precede arena membership")
        native.clock_preparations.append((scene, fps))

    native.Scene, native.CameraFrame = Scene, Frame
    native.Point = object
    native._SceneCore = SimpleNamespace(add=add)
    native.clock_preparations = []
    native._portal_prepare_scene_clock = prepare_scene_clock
    native._FMN_ROOT = native
    native.manim_config = {
        "camera": {"resolution": (120, 80), "fps": 30,
                   "background_color": "#333333", "background_opacity": 1.0},
        "scene": {"default_wait_time": 1., "preview_while_skipping": True},
        "file_writer": {"video_crf": None},
    }
    native._resolved_camera = lambda _: dict(native.manim_config["camera"])
    # The resolution the engine bound its frame constants to (fm-8azr).
    native._DEFAULT_RESOLUTION = native.manim_config["camera"]["resolution"]
    native._cwd_custom_config = lambda: None
    native._itertools = itertools
    native._pathlib = __import__("pathlib")
    native._sys = sys
    selected = [node for node in TREE.body if isinstance(node, ast.FunctionDef)
                and node.name in {"_portal_configuration_section", "_reference_camera_layer"}]
    utilities = next(node for node in TREE.body if isinstance(node, ast.FunctionDef)
                     and node.name == "_install_reference_utils")
    selected += [node for node in utilities.body if isinstance(node, ast.FunctionDef)
                 and node.name == "merge_dicts_recursively"]
    selected += [node for node in TREE.body if isinstance(node, ast.ClassDef)
                 and node.name == "SceneFileWriter"]
    # ubs:ignore -- executes only definitions AST-parsed from this repository's fixed bootstrap file.
    exec(compile(ast.Module(body=selected, type_ignores=[]), str(BOOTSTRAP), "exec"), vars(native))
    install_scene_camera_configuration(native)
    return native


class SceneConfigurationProtocolTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.native = native_boundary()
        self.config_module = ModuleType("manimlib.config")
        self.config_module.manim_config = self.native.manim_config
        self.native.config = self.config_module
        modules = patch.dict(sys.modules, {"manimlib": self.native, "manimlib.config": self.config_module})
        modules.start()
        self.addCleanup(modules.stop)
        self.path = self.root / "lesson.py"
        self.path.write_text("import manimlib as m\nclass Lesson(m.Scene): pass\n")
        self.configuration = {
            "values": {
                "camera": dict(self.native.manim_config["camera"], fps=24),
                "scene": {"default_wait_time": .25, "preview_while_skipping": False,
                          "show_animation_progress": True, "leave_progress_bars": True},
                "file_writer": {"ffmpeg_bin": "lesson-ffmpeg", "video_crf": 0,
                                "video_preset": "slow", "video_tune": "animation",
                                "audio_bitrate": 192000},
            },
            "overrides": {},
            "explicit_overrides": {},
        }

    def source(self):
        return SceneSource(self.path, self.native.Scene, configuration=self.configuration)

    def test_actual_installer_consumes_scene_and_encoder_layers(self):
        with self.source() as source:
            scene = source.scenes["Lesson"]()
            self.assertEqual(scene.default_wait_time, .25)
            self.assertEqual((scene.preview_while_skipping, scene.show_animation_progress,
                              scene.leave_progress_bars), (False, True, True))
            self.assertEqual(scene.file_writer.ffmpeg_bin, "lesson-ffmpeg")
            self.assertEqual(scene.file_writer.video_crf, 0)
            self.assertEqual(scene.file_writer.video_preset, "slow")
            self.assertEqual(scene.file_writer.video_tune, "animation")
            self.assertEqual(scene.file_writer.audio_bitrate, 192000)
            self.assertIs(scene.mobjects[0], scene.frame)
            self.assertEqual(self.native.clock_preparations, [(scene, 24)])
            self.assertNotIn("_camera", vars(scene))

    def test_certified_cli_camera_scopes_import_and_initial_clock_and_binds_flags(self):
        options = {"reproducible": True, "_resolution_explicit": True, "fps": "12",
                   "transparent": True}
        config, *_ = resolve_render_configuration(self.native, options, 72, 48, 12)
        camera = self.native.manim_config["camera"]
        initial = dict(camera)
        reads = []
        self.native._cwd_custom_config = lambda: reads.append("custom_config.yml") or "configured"
        self.native._resolved_camera = lambda text: dict(initial, background_color="#123456")
        self.path.write_text(
            "import manimlib as m\n"
            "camera = m.manim_config['camera']\n"
            "at_import = (camera['resolution'], camera['fps'], camera['background_opacity'], "
            "camera['background_color'])\nclass Lesson(m.Scene): pass\n")
        with SceneSource(self.path, self.native.Scene, configuration=config) as loaded:
            self.assertEqual(loaded.module.at_import, ((72, 48), 12, 0., "#123456"))
            scene = loaded.scenes["Lesson"]()
            self.assertEqual(self.native.clock_preparations, [(scene, 12)])
            self.assertEqual(scene.camera_config, dict(initial, resolution=(72, 48), fps=12,
                                                       background_color="#123456", background_opacity=0.))
            self.assertEqual(self.native._portal_configuration_section("scene"), {})
            self.assertEqual(self.native._portal_configuration_section("file_writer"), {})
            self.native.manim_config["camera"]["fps"] = 20
            self.assertEqual(loaded.sources["__fmn_cli__/camera.json"],
                             b'{"background_opacity":0.0,"fps":12,"resolution":[72,48]}')
        self.assertEqual(reads, ["custom_config.yml"])
        self.assertIs(self.native.manim_config["camera"], camera)
        self.assertEqual(camera, initial)

    def test_scope_installed_on_a_distinct_package_reaches_the_native_reader(self):
        # In the installed wheel the manimlib package is not the native module
        # that defines the reader; SceneSource marks the package (fm-upbk).
        package = ModuleType("manimlib")
        package.__path__ = []
        package.Scene, package.config = self.native.Scene, self.config_module
        package.manim_config = self.native.manim_config
        with patch.dict(sys.modules, {"manimlib": package}):
            with self.source() as source:
                self.assertNotIn("_portal_cli_configuration", vars(self.native))
                scene = source.scenes["Lesson"]()
                self.assertEqual(scene.default_wait_time, .25)
                self.assertEqual(scene.file_writer.video_preset, "slow")
            self.assertNotIn("_portal_cli_configuration", vars(package))
        self.assertEqual(self.native.Scene().default_wait_time, 1.)

    def test_constructor_options_win_including_false_and_zero(self):
        with self.source() as source:
            scene = source.scenes["Lesson"](
                default_wait_time=0, show_animation_progress=False, leave_progress_bars=False,
                preview_while_skipping=True, file_writer_config={"video_crf": None})
            self.assertEqual(scene.default_wait_time, 0)
            self.assertEqual((scene.show_animation_progress, scene.leave_progress_bars,
                              scene.preview_while_skipping), (False, False, True))
            self.assertIsNone(scene.file_writer.video_crf)
            self.assertEqual(scene.file_writer.video_preset, "slow")

    def test_recursive_writer_precedence_does_not_mutate_inputs(self):
        # An authored writer may accept nested extension config; its ordinary
        # fields still pass through the real SceneFileWriter initializer.
        original_writer = self.native.SceneFileWriter
        class AuthoredWriter(original_writer):
            def __init__(self, scene, metadata, **config):
                super().__init__(scene, **config)
                self.metadata = metadata
        self.native.SceneFileWriter = AuthoredWriter
        self.configuration["values"]["file_writer"]["metadata"] = {"owner": "lesson"}
        self.path.write_text(
            "import manimlib as m\n"
            "class Lesson(m.Scene):\n"
            "    default_file_writer_config = {'video_crf': 18, 'metadata': {'class': 7}}\n")
        overrides = {"video_crf": 16, "metadata": {"constructor": 9}}
        with self.source() as source:
            cls = source.scenes["Lesson"]
            snapshot = deepcopy(cls.default_file_writer_config)
            scene = cls(file_writer_config=overrides)
            self.assertEqual(scene.file_writer.video_crf, 16)
            self.assertEqual(scene.file_writer.metadata,
                             {"owner": "lesson", "class": 7, "constructor": 9})
            self.assertEqual(cls.default_file_writer_config, snapshot)
            self.assertEqual(overrides, {"video_crf": 16, "metadata": {"constructor": 9}})

    def test_authored_class_wait_default_wins_even_if_equal_to_base(self):
        self.path.write_text(
            "import manimlib as m\nclass Parent(m.Scene):\n    default_wait_time = 1.0\n"
            "class Lesson(Parent): pass\n")
        with self.source() as source:
            self.assertEqual(source.scenes["Lesson"]().default_wait_time, 1.)
            self.assertEqual(source.scenes["Lesson"](default_wait_time=.75).default_wait_time, .75)

    def test_import_time_edits_reach_later_constructors(self):
        self.path.write_text(
            "import manimlib as m\n"
            "m.manim_config['scene']['default_wait_time'] = .5\n"
            "m.manim_config['file_writer']['video_crf'] = 12\n"
            "class Lesson(m.Scene): pass\n")
        with self.source() as source:
            scene = source.scenes["Lesson"]()
            self.assertEqual((scene.default_wait_time, scene.file_writer.video_crf), (.5, 12))
            self.native.manim_config["file_writer"]["video_crf"] = 8
            self.assertEqual(source.scenes["Lesson"]().file_writer.video_crf, 8)
            self.assertEqual(scene.file_writer.video_crf, 12)

    def test_completed_scope_restores_nested_mapping_identities_and_values(self):
        live = self.native.manim_config
        scene, writer = live["scene"], live["file_writer"]
        original = deepcopy(live)
        with self.source() as source:
            made = source.scenes["Lesson"]()
            self.assertEqual(made.file_writer.video_crf, 0)
            self.native.manim_config["file_writer"]["video_crf"] = 12
            self.native.manim_config["scene"]["default_wait_time"] = 99
        self.assertIs(self.native.manim_config, live)
        self.assertIs(live["scene"], scene)
        self.assertIs(live["file_writer"], writer)
        self.assertIs(self.config_module.manim_config, live)
        self.assertEqual(live, original)
        self.assertEqual(self.native.Scene().default_wait_time, 1.)
        self.assertNotIn("video_crf", vars(self.native.Scene().file_writer))

    def test_constructor_failure_and_interrupt_restore_configuration(self):
        live, original = self.native.manim_config, deepcopy(self.native.manim_config)
        writer = live["file_writer"]
        for error in ("ValueError('construction')", "KeyboardInterrupt()"):
            with self.subTest(error=error):
                self.path.write_text(
                    "import manimlib as m\nclass Lesson(m.Scene):\n"
                    "    def __init__(self):\n        super().__init__()\n"
                    "        assert self.file_writer.video_crf == 0\n"
                    "        m.manim_config['file_writer']['video_crf'] = 12\n"
                    "        raise " + error + "\n")
                with self.assertRaises((ValueError, KeyboardInterrupt)):
                    with self.source() as source:
                        source.scenes["Lesson"]()
                self.assertEqual(live, original)
                self.assertIs(live["file_writer"], writer)
                self.assertNotIn("_portal_cli_configuration", vars(self.native))

    def test_bad_writer_override_is_named_before_writer_creation(self):
        with self.source() as source:
            with self.assertRaisesRegex(TypeError, "file_writer_config must be a dict"):
                source.scenes["Lesson"](file_writer_config=[])

    def test_writer_retains_explicit_quality_values_for_native_validation(self):
        class NoConversion:
            def __int__(self):
                raise AssertionError("integer conversion belongs to native admission")
            def __str__(self):
                raise AssertionError("string conversion belongs to native admission")
        value = NoConversion()
        scene = self.native.Scene(file_writer_config={"video_crf": value, "video_preset": value,
                                                     "video_tune": None, "audio_bitrate": value})
        self.assertIs(scene.file_writer.video_crf, value)
        self.assertIs(scene.file_writer.video_preset, value)
        self.assertIs(scene.file_writer.audio_bitrate, value)
        self.assertIsNone(scene.file_writer.video_tune)
        with self.assertRaisesRegex(TypeError, "unexpected keyword arguments: misspelled_quality"):
            self.native.Scene(file_writer_config={"misspelled_quality": 16})

    def test_unscoped_scene_keeps_existing_constructor_defaults(self):
        # A config mapping alone is not an authorization to change the audited
        # unscoped/certified behavior. Only SceneSource's configured scope opts in.
        self.native.manim_config["scene"]["default_wait_time"] = 9
        self.native.manim_config["file_writer"]["video_crf"] = 12
        scene = self.native.Scene()
        self.assertEqual(scene.default_wait_time, 1.)
        self.assertEqual(scene.file_writer_config, {})


    def font_catalog_boundary(self, initial=None):
        rules = self.native._font_rules = dict(initial or {})
        changes = []
        available = {"Computer Modern", "CM Typewriter", "IBM Plex Sans"}

        def apply(mapping):
            if any(target not in available for target in mapping.values()):
                raise ValueError("fallback target is unavailable")
            previous = dict(rules)
            rules.clear()
            rules.update(mapping)
            changes.append(("apply", dict(mapping)))

            class Scope:
                closed = False

                def close(self):
                    if not self.closed:
                        self.closed = True
                        rules.clear()
                        rules.update(previous)
                        changes.append(("restore", dict(previous)))

            return Scope()

        self.native._font_family_fallbacks = apply
        return rules, changes

    def test_family_fallbacks_reach_native_catalog_before_import_and_restore(self):
        original_rules = {"Earlier": "Computer Modern"}
        rules, changes = self.font_catalog_boundary(original_rules)
        text = self.native.manim_config["text"] = {
            "font": "Computer Modern", "family_fallbacks": dict(original_rules),
        }
        old_mapping = text["family_fallbacks"]
        requested = {"Consolas": "CM Typewriter"}
        self.configuration["values"]["text"] = {
            "font": "Computer Modern", "family_fallbacks": requested,
        }
        self.path.write_text(
            "import manimlib as m\n"
            "engine = getattr(m, '_native', m)\n"
            "at_import = dict(engine._font_rules)\n"
            "visible = dict(m.manim_config['text']['family_fallbacks'])\n"
            "class Lesson(m.Scene): pass\n")
        # The installed package forwards to a distinct extension module.
        package = ModuleType("manimlib")
        package.__path__ = []
        package._native = self.native
        package.Scene = self.native.Scene
        package.manim_config = self.native.manim_config
        with patch.dict(sys.modules, {"manimlib": package}):
            with self.source() as source:
                self.assertEqual(source.module.at_import, requested)
                self.assertEqual(source.module.visible, requested)
                self.assertEqual(rules, requested)
                package.manim_config["text"]["family_fallbacks"]["Consolas"] = "IBM Plex Sans"
                self.assertEqual(rules, requested)
            self.assertIs(package.manim_config["text"], text)
        self.assertIs(text["family_fallbacks"], old_mapping)
        self.assertEqual(old_mapping, original_rules)
        self.assertEqual(rules, original_rules)
        self.assertEqual(changes, [("apply", requested), ("restore", original_rules)])

    def test_empty_family_fallback_map_clears_only_the_configured_scope(self):
        previous = {"Consolas": "CM Typewriter"}
        rules, changes = self.font_catalog_boundary(previous)
        for value in ({}, None):
            with self.subTest(value=value):
                self.configuration["values"]["text"] = {"family_fallbacks": value}
                with self.source():
                    self.assertEqual(rules, {})
                    self.assertEqual(self.native.manim_config["text"]["family_fallbacks"], {})
                self.assertEqual(rules, previous)
        self.assertEqual(changes, [("apply", {}), ("restore", previous)] * 2)

    def test_family_fallback_admission_failure_precedes_source_effects(self):
        previous = {"Earlier": "Computer Modern"}
        rules, changes = self.font_catalog_boundary(previous)
        original = deepcopy(self.native.manim_config)
        self.native.source_ran = False
        self.path.write_text(
            "import manimlib as m\nm.source_ran = True\n"
            "class Lesson(m.Scene): pass\n")
        self.configuration["values"]["text"] = {
            "family_fallbacks": {"Consolas": "Missing Target"},
        }
        with self.assertRaisesRegex(ValueError, "fallback target is unavailable"):
            with self.source():
                self.fail("invalid fallback mapping imported the project")
        self.assertFalse(self.native.source_ran)
        self.assertEqual(rules, previous)
        self.assertEqual(self.native.manim_config, original)
        self.assertEqual(changes, [])
        # Failure also releases the import owner and permits the next project.
        self.configuration["values"]["text"]["family_fallbacks"] = {}
        with self.source():
            self.assertTrue(self.native.source_ran)
        self.assertEqual(rules, previous)

    def test_failed_source_import_restores_native_font_rules(self):
        previous = {"Earlier": "Computer Modern"}
        rules, changes = self.font_catalog_boundary(previous)
        original = deepcopy(self.native.manim_config)
        self.configuration["values"]["text"] = {
            "family_fallbacks": {"Consolas": "CM Typewriter"},
        }
        for expression in ("RuntimeError('source failed')", "KeyboardInterrupt()"):
            with self.subTest(expression=expression):
                self.path.write_text("raise " + expression + "\n")
                with self.assertRaises((RuntimeError, KeyboardInterrupt)):
                    with self.source():
                        self.fail("failed source imported successfully")
                self.assertEqual(rules, previous)
                self.assertEqual(self.native.manim_config, original)
        self.assertEqual([kind for kind, _ in changes], ["apply", "restore", "apply", "restore"])

    def test_file_fallbacks_are_supported_without_widening_certified_configuration(self):
        resolved = deepcopy(self.configuration)
        requested = {"Consolas": "CM Typewriter"}
        resolved["values"]["text"] = {"family_fallbacks": requested}
        resolved["values"]["directories"] = {}
        resolved["explicit_overrides"] = {"text": {"family_fallbacks": requested}}
        self.native._resolved_portal_config = lambda custom, explicit: resolved
        path = self.root / "fallbacks.yml"
        path.write_text("text:\n  family_fallbacks:\n    Consolas: CM Typewriter\n")
        options = {"config_file": str(path), "_resolution_explicit": True}
        original_is_file = Path.is_file
        with patch.object(Path, "is_file",
                          lambda path: path.name != "custom_config.yml" and original_is_file(path)):
            configuration, width, height, fps = resolve_render_configuration(
                self.native, options, 72, 48, 12)
        self.assertEqual(configuration["values"]["text"]["family_fallbacks"], requested)
        self.assertEqual((width, height, fps), (72, 48, 12))
        with self.assertRaisesRegex(RuntimeError, "certified configuration-file/color provenance"):
            resolve_render_configuration(
                self.native, dict(options, reproducible=True), 72, 48, 12)


if __name__ == "__main__":
    unittest.main()
