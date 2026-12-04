"""Pure console syntax and option propagation, not native render evidence."""
import importlib.util
from pathlib import Path
from types import SimpleNamespace
import unittest

# This can also run without a built extension: python tests/video_cli_unit.py.
_path = Path(__file__).resolve().parents[1] / "python/fmn_python/video_cli.py"
if not _path.is_file():
    _path = Path(__file__).with_name("video_cli.py")
_spec = importlib.util.spec_from_file_location("fmn_video_cli_unit_target", _path)
v = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(v)


class VideoCliTests(unittest.TestCase):
    def test_hdr_request_is_explicit_and_keeps_legacy_values(self):
        for token, value in (("--hdr-pq", True), ("--hdr-pq=true", True), ("--hdr-pq=false", False)):
            self.assertEqual(v.take_video_options(["scene.py", token]),
                             (["scene.py"], {"hdr_pq": value}))
        for tokens in (("--hdr-pq", "--hdr-pq=false"), ("--hdr-pq=1",), ("--hdr-pq=",),
                       ("--hdr-pq=TRUE",), ("--hdr-pq=not-a-bool",)):
            with self.assertRaises(ValueError):
                v.take_video_options(tokens)
        self.assertEqual(
            v.take_video_options(["--file_name", "--hdr-pq"], {"--file_name"}),
            (["--file_name", "--hdr-pq"], {}),
        )
        writer = SimpleNamespace(hdr_pq=True)
        v.apply_video_options(SimpleNamespace(file_writer=writer), {"hdr_pq": False})
        self.assertIs(writer.hdr_pq, False)

    def test_hdr_refuses_nonvideo_alpha_and_explicit_sdr_wires(self):
        for format in ("mp4", "mov"):
            for wire in (None, "auto", "p010", "P010LE", "yuv420p10le"):
                v.validate_video_format(format, {"hdr_pq": True, "pix_fmt": wire})
            for wire in ("rgba", "bgra", "nv12", "yuv420p"):
                with self.assertRaisesRegex(ValueError, "P010"):
                    v.validate_video_format(format, {"hdr_pq": True, "pix_fmt": wire})
            with self.assertRaisesRegex(ValueError, "opaque"):
                v.validate_video_format(format, {"hdr_pq": True}, transparent=True)
        for format in ("png", "png_sequence", "gif", "y4m", "wav", "svg", "fmtl"):
            with self.assertRaisesRegex(ValueError, "MP4/MOV"):
                v.validate_video_format(format, {"hdr_pq": True})
            v.validate_video_format(format, {"hdr_pq": False})
            with self.assertRaisesRegex(ValueError, "MP4/MOV"):
                v.validate_writer_video_format(SimpleNamespace(hdr_pq=True), format)
        for value in (None, 0, 1, "true", "false"):
            with self.assertRaisesRegex(TypeError, "bool"):
                v.validate_video_format("mp4", {"hdr_pq": value})

    def test_wav_dither_seed_is_explicit_u64_and_not_a_video_control(self):
        for seed in (0, 17, (1 << 64) - 1):
            for tokens in (["--audio-dither-seed", str(seed)], [f"--audio-dither-seed={seed}"]):
                self.assertEqual(v.take_video_options(tokens), ([], {"audio_dither_seed": seed}))
            v.validate_video_format("wav", {"audio_dither_seed": seed})
        for value in ("", "-1", "+1", "1.5", "true", "١", str(1 << 64), "1" * 1000):
            with self.assertRaises(ValueError):
                v.take_video_options(["--audio-dither-seed", value])
        with self.assertRaises(ValueError):
            v.take_video_options(["--audio-dither-seed=0", "--audio-dither-seed=1"])
        for format in ("mp4", "mov", "png", "png_sequence", "gif", "y4m", "svg", "fmtl"):
            with self.assertRaisesRegex(ValueError, "native wav"):
                v.validate_video_format(format, {"audio_dither_seed": 0})
            v.validate_video_format(format, {"audio_dither_seed": None})
        writer = SimpleNamespace(audio_dither_seed=17, video_crf=16)
        v.apply_video_options(SimpleNamespace(file_writer=writer), {"audio_dither_seed": 0})
        self.assertEqual(writer.audio_dither_seed, 0)
        self.assertEqual(writer.video_crf, 16)
        self.assertEqual(
            v.take_video_options(["--file_name", "--audio-dither-seed", "--audio-dither-seed=5"],
                                 {"--file_name"}),
            (["--file_name", "--audio-dither-seed"], {"audio_dither_seed": 5}),
        )

    def test_ffmpeg_limits_preserve_64_bit_units_and_all_dispatch_forms(self):
        for flag, name in v._LIMIT_FLAGS.items():
            for value in (1, 86400, 1 << 40, (1 << 64) - 1):
                for tokens in ([flag, str(value)], [f"{flag}={value}"]):
                    self.assertEqual(v.take_video_options(tokens), ([], {name: value}))
            for value in ("0", "-1", "+1", "1.5", "nan", "1e6", "", "١٦",
                          str(1 << 64), "1" * 1000):
                with self.assertRaises(ValueError):
                    v.take_video_options([flag, value])
            with self.assertRaises(ValueError):
                v.take_video_options([flag, "1", f"{flag}=2"])
            self.assertEqual(v.take_video_options(["--file_name", flag, f"{flag}=5"], {"--file_name"}),
                             (["--file_name", flag], {name: 5}))
            for format in ("mp4", "mov", "wav"):
                v.validate_video_format(format, {name: 17})
            v.validate_video_format("mov", {name: 17}, transparent=True)
            for format in ("png", "png_sequence", "gif", "y4m", "svg", "fmtl"):
                with self.assertRaisesRegex(ValueError, "ffmpeg resource"):
                    v.validate_video_format(format, {name: 17})
            writer = SimpleNamespace(video_crf=16)
            v.apply_video_options(SimpleNamespace(file_writer=writer), {name: 17})
            self.assertEqual(getattr(writer, name), 17)
            self.assertEqual(writer.video_crf, 16)

    def test_every_crf_in_both_spellings(self):
        for crf in range(52):
            for tokens in (["--crf", str(crf)], [f"--crf={crf}"]):
                with self.subTest(tokens=tokens):
                    self.assertEqual(v.take_video_options(tokens), ([], {"video_crf": crf}))

    def test_bit_rates_remain_bits_not_kilobits_or_strings(self):
        for value in (1, 256000, 12000000, (1 << 32) - 1):
            self.assertEqual(v.take_video_options(["--video-bitrate", str(value)])[1],
                             {"video_bitrate": value})

    def test_audio_bitrate_is_separate_and_allowed_with_alpha(self):
        for value in (1, 96000, 192000, (1 << 32) - 1):
            tokens = [f"--audio-bitrate={value}", "--crf=16"]
            self.assertEqual(v.take_video_options(tokens)[1], {"audio_bitrate": value, "video_crf": 16})
            writer = SimpleNamespace(video_crf=28)
            v.apply_video_options(SimpleNamespace(file_writer=writer), {"audio_bitrate": value})
            self.assertEqual(writer.audio_bitrate, value)
            self.assertEqual(writer.video_crf, 28)
        v.validate_video_format("mov", {"audio_bitrate": 192000}, transparent=True)
        for value in ("0", "-1", "1.5", "4294967296", "192k", "1" * 1000):
            with self.assertRaises(ValueError):
                v.take_video_options(["--audio-bitrate", value])
        with self.assertRaises(ValueError):
            v.take_video_options(["--audio-bitrate=96000", "--audio-bitrate=192000"])
        for format in ("png", "gif", "y4m", "wav", "fmtl"):
            with self.assertRaises(ValueError):
                v.validate_video_format(format, {"audio_bitrate": 192000})

    def test_mixed_forms_keep_native_option_values_verbatim(self):
        original = ["--ffmpeg_bin", "--crf", "--preset=slow", "--file_name", "--tune",
                    "--format", "mov", "--crf", "0", "--tune", "animation"]
        forwarded, overrides = v.take_video_options(original, {"--ffmpeg_bin", "--file_name", "--format"})
        self.assertEqual(forwarded, ["--ffmpeg_bin", "--crf", "--file_name", "--tune", "--format", "mov"])
        self.assertEqual(overrides, {"video_preset": "slow", "video_crf": 0, "video_tune": "animation"})
        self.assertEqual(original[2], "--preset=slow")

    def test_checkpoint_input_filenames_are_not_video_options(self):
        original = ["--checkpoint-input", "--crf", "--checkpoint-input", "--hdr-pq",
                    "--preset=slow"]
        forwarded, overrides = v.take_video_options(original, {"--checkpoint-input"})
        self.assertEqual(forwarded, original[:-1])
        self.assertEqual(overrides, {"video_preset": "slow"})

    def test_invalid_numbers(self):
        for flag, values in (("--crf", ("52", "-1", "+1", "1.0", "nan", "", " 16", "١٦", "1" * 1000)),
                             ("--video-bitrate", ("0", "4294967296", "12M", "1e6", "-1", ""))):
            for value in values:
                with self.subTest(flag=flag, value=value):
                    with self.assertRaises(ValueError):
                        v.take_video_options([flag, value])

    def test_no_argv_fragments_or_selector_values(self):
        for flag in ("--preset", "--tune"):
            for value in ("Slow", "slow -vf eq", "animation,grain", "\x00", "", "--skip_animations", "a" * 33):
                with self.subTest(flag=flag, value=value):
                    with self.assertRaises(ValueError):
                        v.take_video_options([flag, value])
        # Native Reel, not this lexer, owns the catalog and encoder matrix.
        self.assertEqual(v.take_video_options(["--preset", "nativecatalogcheck"])[1],
                         {"video_preset": "nativecatalogcheck"})

    def test_missing_duplicates_and_conflicting_modes(self):
        for tokens in (["--crf"], ["--preset="], ["--crf", "1", "--crf=1"],
                       ["--preset=slow", "--preset", "fast"],
                       ["--crf=0", "--video-bitrate=1000000"]):
            with self.subTest(tokens=tokens):
                with self.assertRaises(ValueError):
                    v.take_video_options(tokens)

    def test_native_and_alpha_formats_refuse_not_ignore(self):
        for format in ("png", "png_sequence", "svg", "gif", "y4m", "wav", "fmtl"):
            v.validate_video_format(format, {})
            with self.assertRaises(ValueError):
                v.validate_video_format(format, {"video_crf": 0})
        for format in ("mp4", "mov"):
            v.validate_video_format(format, {"video_crf": 0})
            with self.assertRaises(ValueError):
                v.validate_video_format(format, {"video_crf": 0}, transparent=True)

    def test_application_preserves_zero_and_unrelated_writer_state(self):
        writer = SimpleNamespace(video_crf=28, video_preset="fast", saturation=1.0)
        scene = SimpleNamespace(file_writer=writer, camera=object())
        settings = {"video_crf": 0, "video_preset": None, "video_tune": "animation", "unrelated": 99}
        v.apply_video_options(scene, settings)
        self.assertIs(scene.file_writer, writer)
        self.assertEqual(vars(writer), {"video_crf": 0, "video_preset": "fast", "saturation": 1.0,
                                       "video_tune": "animation"})
        self.assertEqual(settings["video_preset"], None)

    def test_video_does_not_evaluate_getters_twice(self):
        class Writer:
            def __getattr__(self, name):
                raise RuntimeError("authored getter")
        for format in ("mp4", "mov"):
            v.validate_writer_video_format(Writer(), format)
        with self.assertRaisesRegex(RuntimeError, "authored getter"):
            v.validate_writer_video_format(Writer(), "png")
        v.validate_writer_video_format(SimpleNamespace(), "png")
        with self.assertRaises(ValueError):
            v.validate_writer_video_format(SimpleNamespace(video_crf=0), "png")


if __name__ == "__main__":
    unittest.main()
