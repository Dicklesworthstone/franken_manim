"""Speaker-layout admission and receipts; native PCM evidence lives in Rust tests."""
from copy import deepcopy
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))
from fmn_python import BundleExportSession, export_bundle
from fmn_python.bundle_checkpoint import restore_bundle_receipt
from fmn_python.bundle_cli import _audio_configuration
from fmn_python.bundle_export import BundleExportResult, BundleSoundtrackInfo
from fmn_python.parallel_bundle import prepare_bundle_options
from test_bundle_audio_protocol import AudioNative, CapabilityError
from test_render_session_protocol import Scene


class SurroundProtocol(unittest.TestCase):
    def setUp(self):
        self.native = AudioNative()
        self.validated, self.begun = [], []

        def validate(channels, mask):
            self.validated.append((channels, mask))
            if (channels, mask) in ((1, 0), (1, 4), (2, 0), (2, 3)):
                return None
            if channels == 6 and mask in (0x003f, 0x060f):
                return mask
            raise ValueError("unsupported native speaker layout")

        def begin(scene, *arguments, channel_mask=None):
            self.native._portal_begin_bundle(scene, *arguments[:8])
            self.begun.append(("recorded", arguments, channel_mask))
            self.facts = arguments[9], arguments[10], 8, channel_mask

        def compact(scene, *arguments, channel_mask=None):
            self.native._portal_begin_bundle(scene, *arguments[:8])
            self.begun.append(("compact", arguments, channel_mask))
            self.facts = arguments[12], arguments[13], 8, channel_mask

        self.native._portal_validate_bundle_audio_layout = validate
        self.native._portal_begin_soundtrack_bundle = begin
        self.native._portal_begin_compact_bundle = compact
        self.native._portal_finish_soundtrack_bundle = lambda scene: (
            self.native._portal_finish_bundle(scene), self.facts)
        imported = patch.dict(sys.modules, {"manimlib": self.native})
        imported.start()
        self.addCleanup(imported.stop)

    def test_recorded_compact_and_camera_exports_retain_explicit_speaker_identity(self):
        for storage in ("recorded", "compact"):
            for camera in (False, True):
                for mask in (0x003f, 0x060f):
                    with BundleExportSession(
                            Scene(), "surround.fmtl", audio=True, camera=camera,
                            storage=storage, audio_channels=6, audio_channel_mask=mask) as session:
                        pass
                    self.assertEqual(self.begun[-1][0], storage)
                    self.assertEqual(self.begun[-1][2], mask)
                    receipt = session.result.as_dict()
                    self.assertEqual(receipt["fmtl_minor"], 4)
                    self.assertEqual(receipt["soundtrack"], {
                        "sample_rate": 48_000, "channels": 6,
                        "sample_frames": 8, "channel_mask": mask})
                    if storage == "compact":
                        self.assertEqual(receipt["picture_fmtl_minor"], 3)

    def test_conventional_masks_keep_legacy_native_calls_and_receipt_shape(self):
        for channels, mask in ((1, 0), (1, 4), (2, 0), (2, 3)):
            with BundleExportSession(Scene(), "legacy.fmtl", audio=True,
                                     audio_channels=channels, audio_channel_mask=mask) as session:
                pass
            self.assertIsNone(self.begun[-1][2])
            self.assertEqual(len(self.begun[-1][1]), 14)
            self.assertEqual(session.result.as_dict()["fmtl_minor"], 2)
            self.assertNotIn("channel_mask", session.result.as_dict()["soundtrack"])

    def test_invalid_and_unavailable_layouts_refuse_before_scene_construction(self):
        constructed = []

        class Authored(Scene):
            def __init__(self):
                constructed.append(True)
                super().__init__()

        for channels, mask in ((6, None), (6, 0), (6, 0x0037), (5, 0x003f),
                               (6, True), (6, -1), (6, 1 << 32), (6, "63"), (9, 0x063f)):
            with self.subTest(channels=channels, mask=mask):
                with self.assertRaises((TypeError, ValueError)):
                    export_bundle(Authored, "unused.fmtl", audio=True,
                                  audio_channels=channels, audio_channel_mask=mask)
        with self.assertRaisesRegex(ValueError, "require audio=True"):
            export_bundle(Authored, "unused.fmtl", audio_channel_mask=3)
        with patch.object(self.native, "_portal_validate_bundle_audio_layout", None):
            with self.assertRaisesRegex(CapabilityError, "matching native wheel"):
                export_bundle(Authored, "unused.fmtl", audio=True,
                              audio_channels=6, audio_channel_mask=0x003f)
        self.assertEqual(constructed, [])
        self.assertEqual(self.begun, [])

    def test_cli_decimal_and_hex_masks_share_native_admission(self):
        for encoded in ("1551", "0x060f", "0X060F"):
            options = _audio_configuration([None], [
                ("--bundle-audio-channels", "6"),
                ("--bundle-audio-channel-mask", encoded)], native=self.native)
            self.assertEqual(options["audio_channel_mask"], 0x060f)
        for encoded in (None, "", "0x", "0x0g", "0x100000000", "-1", "True", "4294967296"):
            with self.subTest(encoded=encoded), self.assertRaises((TypeError, ValueError)):
                _audio_configuration([None], [
                    ("--bundle-audio-channels", "6"),
                    ("--bundle-audio-channel-mask", encoded)], native=self.native)

    def test_process_options_freeze_mask_without_changing_legacy_defaults(self):
        settings = {"audio_channels": 6, "audio_channel_mask": 0x003f}
        common = dict(camera=False, audio=True, limits=None, resolution=None, fps=8,
                      threads=None, animation_range=None, subdivide=False,
                      save_last_frame=False, reproducible=False, output_options=None)
        admitted = prepare_bundle_options(self.native, audio_options=settings, **common)
        settings["audio_channel_mask"] = 0x060f
        self.assertEqual(admitted["bundle_audio_options"]["audio_channel_mask"], 0x003f)
        legacy = prepare_bundle_options(self.native, audio_options=None, **common)
        self.assertNotIn("audio_channel_mask", legacy["bundle_audio_options"])

    def test_checkpoint_layout_version_and_scene_plan_all_bind_speaker_identity(self):
        for mask in (0x003f, 0x060f):
            result = BundleExportResult(
                Path.cwd() / "surround.fmtl", 8, 1, 2048, "a" * 64, 8, (64, 36),
                False, BundleSoundtrackInfo(48_000, 6, 8, mask), "compact")
            receipt = result.as_dict()
            plan = {"bundle_camera": False, "bundle_storage": "compact", "bundle_audio": True,
                    "bundle_audio_options": {"audio_sample_rate": 48_000, "audio_channels": 6,
                                             "audio_channel_mask": mask, "max_audio_bytes": 1024},
                    "fps": 8, "resolution": (64, 36),
                    "bundle_limits": {"max_frames": 100, "max_output_bytes": 4096}}
            restored = restore_bundle_receipt(receipt, options=plan)
            self.assertEqual(restored.as_dict(), receipt)
            wrong_plan = deepcopy(plan)
            wrong_plan["bundle_audio_options"]["audio_channel_mask"] = (
                0x060f if mask == 0x003f else 0x003f)
            with self.assertRaisesRegex(ValueError, "layout differs"):
                restore_bundle_receipt(receipt, options=wrong_plan)
            for corrupt in (None, True, 0, 0x0037):
                bad = deepcopy(receipt)
                bad["soundtrack"]["channel_mask"] = corrupt
                with self.assertRaises((TypeError, ValueError)):
                    restore_bundle_receipt(bad)
            bad = deepcopy(receipt)
            bad["fmtl_minor"] = 2
            with self.assertRaisesRegex(ValueError, "format version"):
                restore_bundle_receipt(bad)


if __name__ == "__main__":
    unittest.main()
