"""Actual file registration, geometry, lifetime and certified input witnesses."""
import hashlib
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase

import numpy as np
import manimlib as m
from manimlib.mobject.svg.text_mobject import register_font
from fmn_python import effect_audit

check = TestCase()
# Rename only the fixture's name strings. No workstation fonts are needed,
# and comparing geometry with Plex establishes which outlines were selected.
name = "FMN Test Face"
data = original_font
for encoding in ("ascii", "utf-16-be"):
    data = data.replace("IBM Plex Sans".encode(encoding), name.encode(encoding))
digest = hashlib.sha256(data).hexdigest()
reference = m.Text("Jazz", font="IBM Plex Sans").get_all_points()
assert not np.array_equal(reference, m.Text("Jazz").get_all_points())

with TemporaryDirectory() as folder:
    path = Path(folder) / "unrelated-filename.ttf"
    path.write_bytes(data)
    invalid = path.with_name("corrupt.ttf")
    invalid.write_bytes(b"broken")
    conflict = path.with_name("conflicting.ttf")
    conflict.write_bytes(data + b"another source")
    shadow = path.with_name("bundled.ttf")
    shadow.write_bytes(original_font)

    with check.assertRaises(FileNotFoundError):
        with register_font(path.with_name("missing.ttf")):
            check.fail("missing file accepted")
    for bad in (invalid, shadow):
        with check.assertRaises(ValueError):
            with register_font(bad):
                check.fail("unusable face accepted")
    with check.assertRaisesRegex(ValueError, name):
        m.Text("A", font=name)

    with check.assertRaisesRegex(RuntimeError, "end scope"):
        with register_font(path):
            recorder = effect_audit.begin()
            try:
                check.assertIn(("read/" + digest + "/" + path.name, digest),
                               recorder.inputs(RuntimeError))
            finally:
                recorder.stop()
            with register_font(path):
                saved = m.Text("Jazz", font=name)
                np.testing.assert_array_equal(saved.get_all_points(), reference)
            with check.assertRaises(ValueError):
                with register_font(conflict):
                    check.fail("different bytes shadowed an active family")
            markup = m.MarkupText('<span font_family="FMN Test Face">Jazz</span>')
            np.testing.assert_array_equal(markup.get_all_points(), reference)
            raise RuntimeError("end scope")
    with check.assertRaisesRegex(ValueError, name):
        m.Text("A", font=name)
    np.testing.assert_array_equal(saved.get_all_points(), reference)


# Explicit project rules use the native family resolver for ordinary text,
# styled scopes and Code. They never rewrite the authored Text font string.
from fmn_python.scene_loading import SceneSource

camera = m.Camera(resolution=(64, 40))
mono_points = m.Text("Jazz", font="CM Typewriter").get_all_points()
mono_code = m.Code("x = 12", font="CM Typewriter").get_all_points()
plex_code = m.Code("x = 12", font="IBM Plex Sans").get_all_points()
assert not np.array_equal(mono_points, reference)
assert not m._font_family_available("Consolas")

with TemporaryDirectory() as folder:
    root = Path(folder)
    registered = root / "project-face.ttf"
    registered.write_bytes(data)
    consolas = root / "consolas.ttf"
    consolas_bytes = original_font
    for encoding in ("ascii", "utf-16-be"):
        # Keep every SFNT table offset unchanged, as in the fixture above.
        consolas_bytes = consolas_bytes.replace(
            "IBM Plex Sans".encode(encoding), "Consolas     ".encode(encoding))
    consolas.write_bytes(consolas_bytes)

    scope = m._font_family_fallbacks({
        "Consolas": "CM Typewriter", name: "Computer Modern",
        "Project Mono": "CM Typewriter",
    })
    try:
        mapped = m.Text("Jazz", font="Consolas")
        assert mapped.font == "Consolas"
        np.testing.assert_array_equal(mapped.get_all_points(), mono_points)
        np.testing.assert_array_equal(
            m.MarkupText('<span font_family="Consolas">Jazz</span>').get_all_points(),
            mono_points)
        np.testing.assert_array_equal(
            m.Text("Jazz", t2f={"Jazz": "Consolas"}).get_all_points(), mono_points)
        np.testing.assert_array_equal(
            m.Text("Jazz", local_configs={"Jazz": {"font_family": "Consolas"}}).get_all_points(),
            mono_points)
        np.testing.assert_array_equal(
            m.Code("x = 12", font="Project Mono").get_all_points(), mono_code)
        mapped_png = camera.capture_snapshot(mapped).png()
        assert mapped_png == camera.capture_snapshot(m.Text("Jazz", font="CM Typewriter")).png()

        with check.assertRaisesRegex(ValueError, "Unmapped Request"):
            m.Text("Jazz", font="Unmapped Request")
        with check.assertRaisesRegex(ValueError, "Unavailable Target"):
            m._font_family_fallbacks({"Consolas": "Unavailable Target"})
        np.testing.assert_array_equal(m.Text("Jazz", font="Consolas").get_all_points(), mono_points)

        # A genuine requested face wins even if that key has a configured rule.
        with register_font(consolas):
            np.testing.assert_array_equal(
                m.Text("Jazz", font="Consolas").get_all_points(), reference)
            code = m.Code("x = 12")
            assert code.font == code.native_font == "Consolas"
            np.testing.assert_array_equal(code.get_all_points(), plex_code)
        np.testing.assert_array_equal(m.Code("x = 12").get_all_points(), mono_code)

        # Restoring a policy scope must not discard a face registered inside it.
        with register_font(registered):
            np.testing.assert_array_equal(m.Text("Jazz", font=name).get_all_points(), reference)
            scope.close()
            scope.close()
            np.testing.assert_array_equal(m.Text("Jazz", font=name).get_all_points(), reference)
            with check.assertRaisesRegex(ValueError, "Consolas"):
                m.Text("Jazz", font="Consolas")
    finally:
        scope.close()
    with check.assertRaisesRegex(ValueError, name):
        m.Text("Jazz", font=name)
    assert mapped.font == "Consolas"
    assert camera.capture_snapshot(mapped).png() == mapped_png

    # A configured Code family takes precedence over its historical default.
    scope = m._font_family_fallbacks({"Consolas": "IBM Plex Sans"})
    try:
        code = m.Code("x = 12")
        assert code.font == code.native_font == "Consolas"
        np.testing.assert_array_equal(code.get_all_points(), plex_code)
    finally:
        scope.close()
    code.init_points().center()
    assert (code.font, code.native_font) == ("Consolas", "CM Typewriter")
    np.testing.assert_array_equal(code.get_all_points(), mono_code)
    np.testing.assert_array_equal(m.Code("x = 12").get_all_points(), mono_code)

    # Removing a target neither revives its old bytes nor changes frozen text.
    with register_font(registered):
        scope = m._font_family_fallbacks({"Project Face": name})
        frozen = m.Text("Jazz", font="Project Face")
        frozen_png = camera.capture_snapshot(frozen).png()
    try:
        with check.assertRaisesRegex(ValueError, "Project Face"):
            m.Text("Jazz", font="Project Face")
        assert camera.capture_snapshot(frozen).png() == frozen_png
    finally:
        scope.close()

    # Out-of-order disposal cannot expose an already closed outer policy.
    outer = m._font_family_fallbacks({"Consolas": "CM Typewriter"})
    inner = m._font_family_fallbacks({"Consolas": "IBM Plex Sans"})
    try:
        outer.close()
        np.testing.assert_array_equal(m.Text("Jazz", font="Consolas").get_all_points(), reference)
    finally:
        inner.close()
        outer.close()
    assert not m._font_family_available("Consolas")

    source = root / "font_lesson.py"
    source.write_text(
        "import manimlib as m\n"
        "word = m.Text('Jazz', font='Consolas')\n"
        "class Lesson(m.Scene):\n"
        "    def construct(self):\n"
        "        self.add(word)\n")
    configuration = {
        "values": {"camera": {"resolution": [64, 40]},
                   "text": {"family_fallbacks": {"Consolas": "CM Typewriter"}}},
        "overrides": {},
    }
    with SceneSource(source, m.Scene, configuration=configuration) as loaded:
        word = loaded.module.word
        assert word.font == "Consolas"
        np.testing.assert_array_equal(word.get_all_points(), mono_points)
        scene = loaded.scenes["Lesson"](camera_config={"resolution": (64, 40), "fps": 8})
        scene.construct()
        reference_scene = m.Scene(camera_config={"resolution": (64, 40), "fps": 8})
        reference_scene.add(m.Text("Jazz", font="CM Typewriter"))
        assert (scene.camera.capture_snapshot(*scene.mobjects).png()
                == reference_scene.camera.capture_snapshot(*reference_scene.mobjects).png())
    with check.assertRaisesRegex(ValueError, "Consolas"):
        m.Text("Jazz", font="Consolas")
    assert camera.capture_snapshot(word).png() == mapped_png
