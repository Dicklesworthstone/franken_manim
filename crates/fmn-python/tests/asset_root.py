"""Named assets resolve under the configured asset root, as the Reference finds them.

The Reference finds an asset named by a scene with find_file over the configured
``directories`` (custom_config.yml ``directories.base`` plus its subdirectories):
ImageMobject and TexturedSurface through ``get_full_raster_image_path``, SVGMobject
through ``get_full_vector_image_path``, Scene.add_sound through
``get_full_sound_file_path``. The fixture assets are authored here and are public.
"""
from __future__ import annotations

import gc
import importlib
import struct
import tempfile
import unittest
import wave
import weakref
import zlib
from pathlib import Path

import numpy as np
import manimlib as m
from fmn_python import asset_resolver, effect_audit


PIXELS = np.array([
    [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]],
    [[255, 255, 0, 255], [0, 255, 255, 255], [255, 0, 255, 255]],
], dtype=np.uint8)
SVG = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="6" height="3"/></svg>'


def png(pixels):
    height, width, _ = pixels.shape
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(b"".join(b"\0" + row.tobytes() for row in pixels)))
            + chunk(b"IEND", b""))


class AssetRootTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="fmn asset root ")
        self.root = Path(self.directory.name)
        for name in ("raster_images", "vector_images", "sounds"):
            (self.root / name).mkdir()
        (self.root / "raster_images" / "swatch.png").write_bytes(png(PIXELS))
        (self.root / "vector_images" / "glyph.svg").write_text(SVG)
        with wave.open(str(self.root / "sounds" / "tick.wav"), "wb") as stream:
            stream.setnchannels(1)
            stream.setsampwidth(2)
            stream.setframerate(48000)
            stream.writeframes(struct.pack("<h", 8000) * 2400)
        # The Reference's own mechanism (config.py:235): every subdirectory
        # hangs from directories.base, which custom_config.yml sets.
        config = importlib.import_module("manimlib.config")
        directories = config.manim_config.directories
        self.saved = dict(directories)
        directories["base"] = str(self.root)
        config.update_directory_config(config.manim_config)

    def tearDown(self):
        directories = importlib.import_module("manimlib.config").manim_config.directories
        directories.clear()
        directories.update(self.saved)
        self.directory.cleanup()

    def test_named_assets_resolve_under_the_configured_root(self):
        for name in ("swatch", "swatch.png"):
            image = m.ImageMobject(name, height=2)
            self.assertEqual(Path(image.image_path), self.root / "raster_images" / "swatch.png")
            self.assertEqual((image.pixel_width, image.pixel_height), (3, 2))
        glyph = m.SVGMobject("glyph")
        self.assertAlmostEqual(glyph.get_width() / glyph.get_height(), 2.0, places=6)
        scene = m.Scene()
        scene.add_sound("tick", gain=-3.0)
        self.assertEqual([fact[0] for fact in scene._sound_request_facts()],
                         [str(self.root / "sounds" / "tick.wav")])
        # A skipped cue is not looked up, as in the Reference.
        scene.skip_animations = True
        scene.add_sound("https://example.invalid/skipped.wav")
        self.assertEqual(len(scene._sound_request_facts()), 1)

    def test_resolved_assets_reach_the_rendered_frame_and_the_mix(self):
        scene = m.Scene()
        frame = self.root / "frame.png"
        with scene.render_session(frame, format="png", resolution=(96, 64), fps=8, threads=1):
            scene.add(m.ImageMobject("swatch", height=8))
        pixels = m.ImageMobject(str(frame)).get_pixel_array()
        # The 96x64 frame is 12 units by 8, so the 3x2 swatch fills it: each
        # source pixel is a 32x32 cell centred at x = 16, 48, 80 and y = 16, 48.
        # The sampler filters in linear light, so a cell centre is nearest its
        # own colour without being exactly it.
        palette = PIXELS[:, :, :3].reshape(-1, 3).astype(int)
        for row, y in enumerate((16, 48)):
            for column, x in enumerate((16, 48, 80)):
                distances = ((palette - pixels[y, x, :3].astype(int)) ** 2).sum(axis=1)
                self.assertEqual(int(np.argmin(distances)), 3 * row + column, (row, column, pixels[y, x]))
        sound = self.root / "mix.wav"
        scene = m.Scene()
        with scene.render_session(sound, format="wav", resolution=(96, 64), fps=8, threads=1):
            scene.add_sound("tick")
            scene.wait(.25)
        with wave.open(str(sound), "rb") as stream:
            frames = stream.readframes(stream.getnframes())
        self.assertTrue(any(frames), "the configured tick.wav was not mixed")

    def test_missing_and_network_assets_refuse_by_name(self):
        with self.assertRaises(OSError) as caught:
            m.ImageMobject("absent")
        self.assertEqual(str(caught.exception), "absent not Found")
        with self.assertRaises(OSError) as caught:
            m.SVGMobject("absent")
        self.assertEqual(str(caught.exception), "absent not Found")
        for make in (lambda: m.ImageMobject("https://example.invalid/a.png"),
                     lambda: m.Scene().add_sound("https://example.invalid/a.wav")):
            with self.assertRaisesRegex(m._CapabilityError, "AssetFetcher"):
                make()
        # A sound the lookup cannot find is recorded as authored, and the mix
        # refuses it by name (BN-14).
        scene = m.Scene()
        scene.add_sound("absent")
        self.assertEqual([fact[0] for fact in scene._sound_request_facts()], ["absent"])
        destination = self.root / "absent.wav"
        scene = m.Scene()
        with self.assertRaisesRegex(OSError, "absent"):
            with scene.render_session(destination, format="wav", resolution=(96, 64), fps=8,
                                      threads=1):
                scene.add_sound("absent")
                scene.wait(.25)
        self.assertFalse(destination.exists())

    def test_host_resolver_urls_reach_native_assets_frames_and_audio(self):
        image_url = "https://example.invalid/swatch.png"
        svg_url = "https://example.invalid/glyph.svg"
        sound_url = "https://example.invalid/tick.wav"
        assets = {
            image_url: self.root / "raster_images" / "swatch.png",
            svg_url: self.root / "vector_images" / "glyph.svg",
            sound_url: self.root / "sounds" / "tick.wav",
        }
        calls = []
        def resolve(url):
            calls.append(url)
            return assets[url]
        with asset_resolver(resolve):
            image = m.ImageMobject(image_url, height=2)
            self.assertTrue(np.array_equal(image.get_pixel_array(), PIXELS))
            self.assertEqual(Path(image.image_path), assets[image_url])
            glyph = m.SVGMobject(svg_url)
            self.assertAlmostEqual(glyph.get_width() / glyph.get_height(), 2.0, places=6)
            frames = []
            for ordinal, source in enumerate((str(assets[image_url]), image_url)):
                frame = self.root / f"host-resolved-{ordinal}.png"
                scene = m.Scene()
                with scene.render_session(frame, format="png", resolution=(96, 64), fps=8, threads=1):
                    scene.add(m.ImageMobject(source, height=8))
                frames.append(frame.read_bytes())
            self.assertEqual(frames[0], frames[1], "URL resolution changed native image rendering")
            sound = self.root / "host-resolved.wav"
            scene = m.Scene()
            with scene.render_session(sound, format="wav", resolution=(96, 64), fps=8, threads=1):
                scene.add_sound(sound_url)
                scene.wait(.25)
            with wave.open(str(sound), "rb") as stream:
                self.assertTrue(any(stream.readframes(stream.getnframes())))
        self.assertEqual(calls, [image_url, svg_url, image_url, sound_url])

    def test_host_resolver_refuses_during_a_real_python_certified_capture(self):
        calls = []
        recorder = effect_audit.begin()
        try:
            with asset_resolver(lambda url: calls.append(url) or self.root / "raster_images" / "swatch.png"):
                with self.assertRaisesRegex(m._CapabilityError, "certified rendering"):
                    m.ImageMobject("https://example.invalid/swatch.png")
        finally:
            recorder.stop()
        self.assertEqual(calls, [])

    def test_direct_certified_png_and_wav_block_resolvers_until_abort(self):
        self.assertFalse(m._native_certification_active())
        for format in ("png", "wav"):
            with self.subTest(format=format):
                calls = []
                scene = m.Scene()
                destination = self.root / f"direct-certified.{format}"
                scene._begin_native_output(str(destination), format, 96, 64, 8, 1, 0, True)
                try:
                    self.assertFalse(effect_audit.certification_active())
                    self.assertTrue(m._native_certification_active())
                    with asset_resolver(lambda url: calls.append(url) or self.root / "raster_images" / "swatch.png"):
                        with self.assertRaisesRegex(m._CapabilityError, "certified rendering"):
                            m.ImageMobject("https://example.invalid/swatch.png")
                    self.assertEqual(calls, [])
                finally:
                    scene._abort_render()
                self.assertFalse(m._native_certification_active())
                self.assertFalse(destination.exists())

    def test_certified_acquisition_protects_writer_descriptors_and_releases_on_failure(self):
        find_file = importlib.import_module("manimlib.utils.file_ops").find_file
        for format in ("png", "wav"):
            with self.subTest(format=format):
                scene = m.Scene()
                writer = scene.file_writer
                calls, observed = [], []
                class WriterProxy:
                    def __getattr__(self, name):
                        if name == "audio_dither_seed":
                            observed.append(m._native_certification_active())
                            return find_file("https://example.invalid/dither-input")
                        return getattr(writer, name)
                scene.file_writer = WriterProxy()
                destination = self.root / f"descriptor-refusal.{format}"
                try:
                    with asset_resolver(lambda url: calls.append(url) or self.root / "raster_images" / "swatch.png"):
                        with self.assertRaisesRegex(m._CapabilityError, "certified rendering"):
                            scene._begin_native_output(str(destination), format, 96, 64, 8, 1, 0, True)
                    self.assertEqual(observed, [True])
                    self.assertEqual(calls, [])
                    self.assertFalse(m._native_certification_active())
                    self.assertFalse(destination.exists())
                finally:
                    scene.file_writer = writer
                    scene._abort_render()

    def test_direct_certified_native_ownership_ends_when_the_scene_drops(self):
        for format in ("png", "wav"):
            with self.subTest(format=format):
                scene = m.Scene()
                owner = weakref.ref(scene)
                destination = self.root / f"dropped-certified.{format}"
                scene._begin_native_output(str(destination), format, 96, 64, 8, 1, 0, True)
                self.assertTrue(m._native_certification_active())
                try:
                    del scene
                    gc.collect()
                    self.assertIsNone(owner(), "a dropped Scene retained its native output owner")
                    self.assertFalse(m._native_certification_active())
                    self.assertFalse(destination.exists())
                finally:
                    remaining = owner()
                    if remaining is not None:
                        remaining._abort_render()

    def test_overlapping_native_captures_keep_the_remaining_owner_protected(self):
        image, sound = m.Scene(), m.Scene()
        try:
            image._begin_native_output(str(self.root / "overlap.png"), "png", 96, 64, 8, 1, 0, True)
            sound._begin_native_output(str(self.root / "overlap.wav"), "wav", 96, 64, 8, 1, 0, True)
            self.assertTrue(m._native_certification_active())
            image._abort_render()
            self.assertTrue(m._native_certification_active())
            calls = []
            with asset_resolver(lambda url: calls.append(url) or self.root / "raster_images" / "swatch.png"):
                with self.assertRaisesRegex(m._CapabilityError, "certified rendering"):
                    m.ImageMobject("https://example.invalid/swatch.png")
            self.assertEqual(calls, [])
        finally:
            image._abort_render()
            sound._abort_render()
        self.assertFalse(m._native_certification_active())

    def test_failed_native_wav_finish_releases_certification_ownership(self):
        scene = m.Scene()
        try:
            scene._begin_native_output(str(self.root / "no-cues.wav"), "wav", 96, 64, 8, 1, 0, True)
            self.assertTrue(m._native_certification_active())
            with self.assertRaisesRegex(RuntimeError, "WAV output requires at least one Scene.add_sound cue"):
                scene._finish_render()
            self.assertFalse(m._native_certification_active())
        finally:
            scene._abort_render()

    def test_direct_certified_svg_refuses_before_acquiring_an_output(self):
        scene = m.Scene()
        destination = self.root / "certified.svg"
        try:
            with self.assertRaisesRegex(m._CapabilityError, "certified"):
                scene._begin_native_output(str(destination), "svg", 96, 64, 8, 1, 0, True)
            self.assertFalse(m._native_certification_active())
            self.assertFalse(destination.exists())
        finally:
            scene._abort_render()


suite = unittest.defaultTestLoader.loadTestsFromTestCase(AssetRootTests)
result = unittest.TextTestRunner(verbosity=2).run(suite)
if not result.wasSuccessful():
    raise AssertionError("asset-root acceptance failed")
