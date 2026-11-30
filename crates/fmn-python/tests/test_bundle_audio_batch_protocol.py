"""Audio batch dispatch and real checkpoint I/O with an exporter-boundary spy.

The files below are protocol fixtures, not native FMTL/PCM acceptance evidence.
"""
from copy import deepcopy
import hashlib
import json
from pathlib import Path
import sys
import tempfile
import types
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))
from fmn_python import batch_rendering as batch
from fmn_python.bundle_checkpoint import restore_bundle_receipt
from fmn_python.bundle_export import BundleExportResult, BundleSoundtrackInfo


class CapabilityError(RuntimeError):
    pass


class Scene:
    constructions = []

    def __init__(self, **kwargs):
        self.constructions.append((type(self).__name__, kwargs))


class First(Scene):
    pass


class Second(Scene):
    pass


def audio_receipt_metadata(options):
    """Native-shaped observation fixture; no real source is read or decoded."""
    if options.get("audio_ffmpeg") is not True:
        return {}
    return {
        "audio_inputs": ({
            "path": str(Path.cwd() / "narration-protocol-fixture.wav"),
            "source_sha256": "a" * 64, "pcm_sha256": "b" * 64, "container": "wav",
            "sample_rate": options.get("audio_sample_rate", 48_000),
            "channels": options.get("audio_channels", 2), "sample_frames": 8,
            "decoder": "native-wav", "decoder_sha256": None,
        },),
        "ffmpeg_invocations": (),
        "ffmpeg_limits": {
            "timeout_seconds": 7, "timeout_nanoseconds": 0,
            "max_log_bytes": 1024, "max_artifact_bytes": 64 * 1024 * 1024,
            "max_input_bytes": options.get("max_audio_bytes", 64 * 1024 * 1024),
            "keep_workdir": False,
        },
    }


def native_boundary():
    return types.SimpleNamespace(
        Scene=Scene, _CapabilityError=CapabilityError,
        _PORTAL_BUNDLE_AUDIO_FFMPEG=True,
        _portal_validate_bundle_owner=lambda *args: None,
        _portal_begin_bundle=lambda *args: None,
        _portal_begin_camera_bundle=lambda *args: None,
        _portal_begin_soundtrack_bundle=lambda *args: None,
        _portal_bundle_segment=lambda *args: None,
        _portal_finish_bundle=lambda *args: None,
        _portal_finish_soundtrack_bundle=lambda *args: None,
    )


class AudioBatchProtocol(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name).resolve()
        self.directory = self.root / "bundles"
        self.checkpoint = self.root / "progress.json"
        self.native = native_boundary()
        self.calls, self.failure, self.mutate, self.silent = [], None, None, False
        Scene.constructions = []
        self.imports = patch.dict(sys.modules, {"manimlib": self.native})
        self.imports.start()
        self.addCleanup(self.imports.stop)
        exporter = patch.object(batch, "export_bundle", self.export)
        exporter.start()
        self.addCleanup(exporter.stop)

    def export(self, scene, destination, **options):
        self.calls.append((scene.__name__, deepcopy(options)))
        scene(**(options.get("scene_kwargs") or {}))
        if self.mutate is not None:
            self.mutate()
        if scene is Second and self.failure is not None:
            raise self.failure
        path = Path(destination)
        path.parent.mkdir(parents=True, exist_ok=True)
        data = ("protocol fixture for " + scene.__name__).encode().ljust(256, b".")
        with path.open("xb") as stream:
            stream.write(data)
        soundtrack = None
        if options.get("audio") and not self.silent:
            soundtrack = BundleSoundtrackInfo(options["audio_sample_rate"], options["audio_channels"],
                                             8, options.get("audio_channel_mask"))
        return BundleExportResult(path, 12, 2, len(data), hashlib.sha256(data).hexdigest(),
                                  options.get("fps") or 24, options.get("resolution") or (64, 36),
                                  options.get("camera", False), soundtrack,
                                  **(audio_receipt_metadata(options) if soundtrack is not None else {}))

    def render(self, **options):
        return batch.render_scenes({"First": First, "Second": Second}, self.directory,
                                   format="fmtl", **options)

    def test_audio_options_are_frozen_and_forwarded_to_each_export(self):
        settings = {"audio_sample_rate": 32_000, "audio_channels": 1,
                    "audio_threads": 4, "max_audio_bytes": 8192}
        expected = dict(settings)
        self.mutate = lambda: settings.update(audio_sample_rate=1, audio_channels=2)
        result = self.render(bundle_audio=True, bundle_audio_options=settings, bundle_camera=True)
        self.assertTrue(result.ok)
        self.assertEqual([name for name, _ in self.calls], ["First", "Second"])
        for _, options in self.calls:
            self.assertIs(options["audio"], True)
            self.assertIs(options["camera"], True)
            self.assertEqual({key: options[key] for key in expected}, expected)
        for row in result.as_dict()["outcomes"]:
            self.assertEqual(row["result"]["soundtrack"],
                             {"sample_rate": 32_000, "channels": 1, "sample_frames": 8})
            self.assertEqual(row["result"]["fmtl_minor"], 2)
            self.assertIs(row["result"]["certified_source"], False)

    def test_surround_mask_survives_serial_batch_checkpoint_and_rejects_changed_speakers(self):
        def validate(channels, mask):
            if channels == 6 and mask in (0x003f, 0x060f):
                return mask
            raise ValueError("unsupported native speaker layout")
        self.native._portal_validate_bundle_audio_layout = validate
        settings = {"audio_channels": 6, "audio_channel_mask": 0x003f}
        self.mutate = lambda: settings.update(audio_channel_mask=0x060f)
        result = self.render(bundle_audio=True, bundle_audio_options=settings,
                             checkpoint=self.checkpoint, resume_key="surround-scene")
        self.assertTrue(result.ok)
        self.assertEqual([options["audio_channel_mask"] for _, options in self.calls],
                         [0x003f, 0x003f])
        self.assertTrue(all(row.result.soundtrack.channel_mask == 0x003f for row in result.outcomes))
        self.calls.clear()
        self.mutate = None
        resumed = self.render(bundle_audio=True, bundle_audio_options={
            "audio_channels": 6, "audio_channel_mask": 0x003f},
            checkpoint=self.checkpoint, resume_key="surround-scene", resume=True)
        self.assertTrue(resumed.ok)
        self.assertEqual(self.calls, [])
        self.assertTrue(all(row.result.soundtrack.channel_mask == 0x003f for row in resumed.outcomes))
        with self.assertRaises(ValueError):
            self.render(bundle_audio=True, bundle_audio_options=settings,
                        checkpoint=self.checkpoint, resume_key="surround-scene", resume=True)

    def test_decoder_optin_and_explicit_override_are_frozen_for_each_scene(self):
        settings = {"audio_ffmpeg": True, "max_audio_bytes": 8192}
        override = {"ffmpeg_bin": "./decoder-tools/ffmpeg"}
        expected = str(Path.cwd() / "decoder-tools" / "ffmpeg")
        def mutate():
            settings["audio_ffmpeg"] = False
            override["ffmpeg_bin"] = "changed-by-constructor"
        self.mutate = mutate
        result = self.render(bundle_audio=True, bundle_audio_options=settings,
                             _output_options=override)
        self.assertTrue(result.ok)
        for _, options in self.calls:
            self.assertIs(options["audio_ffmpeg"], True)
            self.assertEqual(options["_output_options"], {"ffmpeg_bin": expected})
        for outcome in result.outcomes:
            self.assertEqual(outcome.result.audio_inputs[0]["decoder"], "native-wav")
            self.assertEqual(outcome.result.ffmpeg_invocations, ())

    def test_decoder_choice_and_optin_are_bound_to_checkpoint_reuse(self):
        settings = {"bundle_audio": True, "bundle_audio_options": {"audio_ffmpeg": True},
                    "_output_options": {"ffmpeg_bin": "ffmpeg-fixture-a"}}
        original = self.render(checkpoint=self.checkpoint, resume_key="decoder-v1", **settings)
        saved = json.loads(self.checkpoint.read_text())["plan"]["options"]
        self.assertIs(saved["bundle_audio_options"]["audio_ffmpeg"], True)
        self.assertEqual(saved["output_options"], {"ffmpeg_bin": "ffmpeg-fixture-a"})
        self.calls.clear()
        Scene.constructions.clear()
        restored = self.render(checkpoint=self.checkpoint, resume=True, resume_key="decoder-v1", **settings)
        self.assertEqual(restored.as_dict(), original.as_dict())
        self.assertEqual(self.calls, [])
        before = self.checkpoint.read_bytes()
        for changed in (
            {**settings, "_output_options": {"ffmpeg_bin": "ffmpeg-fixture-b"}},
            {"bundle_audio": True},
        ):
            with self.subTest(changed=changed), self.assertRaisesRegex(ValueError, "plan|options"):
                self.render(checkpoint=self.checkpoint, resume=True, resume_key="decoder-v1", **changed)
        self.assertEqual(self.calls, [])
        self.assertEqual(Scene.constructions, [])
        self.assertEqual(self.checkpoint.read_bytes(), before)

    def test_decoder_marker_and_narrow_override_refuse_before_construction(self):
        with patch.object(self.native, "_PORTAL_BUNDLE_AUDIO_FFMPEG", False):
            with self.assertRaises(CapabilityError):
                self.render(bundle_audio=True, bundle_audio_options={"audio_ffmpeg": True})
        for override in ({"vcodec": "h264"}, {"ffmpeg_bin": ""}, {"ffmpeg_bin": "bad\0path"},
                         {"ffmpeg_bin": True}, {"ffmpeg_bin": "ffmpeg", "pix_fmt": "rgba"}):
            with self.subTest(override=override), self.assertRaises((TypeError, ValueError)):
                self.render(bundle_audio=True, bundle_audio_options={"audio_ffmpeg": True},
                            _output_options=override)
        with self.assertRaises(ValueError):
            self.render(bundle_audio=True, _output_options={"ffmpeg_bin": "ffmpeg"})
        self.assertEqual(self.calls, [])
        self.assertEqual(Scene.constructions, [])
        self.assertFalse(self.directory.exists())

    def test_default_picture_path_keeps_legacy_kwargs_and_checkpoint_plan(self):
        result = self.render(checkpoint=self.checkpoint, resume_key="v1")
        self.assertTrue(result.ok)
        self.assertTrue(all("audio" not in options for _, options in self.calls))
        plan = json.loads(self.checkpoint.read_text())["plan"]["options"]
        self.assertNotIn("bundle_audio", plan)
        self.assertNotIn("bundle_audio_options", plan)
        self.assertTrue(all("soundtrack" not in row.result.as_dict() for row in result.outcomes))

    def test_invalid_audio_options_refuse_before_constructing_or_exporting(self):
        invalid = [{"bundle_audio": 1}, {"bundle_audio": "yes"},
                   {"bundle_audio_options": {}}, {"bundle_audio": True, "bundle_audio_options": []}]
        for key, values in {
            "audio_sample_rate": (0, -1, True, 384_001, 48_000.0, "48000"),
            "audio_channels": (0, 3, True), "audio_threads": (0, 65, False),
            "max_audio_bytes": (0, 7, 268_435_457, True),
            "audio_ffmpeg": (0, "yes", None), "unknown": (1,),
        }.items():
            invalid.extend({"bundle_audio": True, "bundle_audio_options": {key: value}} for value in values)
        for options in invalid:
            with self.subTest(options=options), self.assertRaises((TypeError, ValueError)):
                self.render(**options)
        self.assertEqual(self.calls, [])
        self.assertEqual(Scene.constructions, [])
        self.assertFalse(self.directory.exists())

    def test_audio_settings_are_not_accepted_for_other_output_formats(self):
        for options in ({"bundle_audio": True}, {"bundle_audio_options": {}}):
            with self.subTest(options=options), self.assertRaisesRegex(ValueError, "fmtl"):
                batch.render_scenes({"First": First}, self.directory, format="wav", **options)
        self.assertEqual(self.calls, [])

    def test_audio_capabilities_are_checked_before_any_scene_runs(self):
        for name in ("_portal_begin_soundtrack_bundle", "_portal_finish_soundtrack_bundle"):
            for camera in (False, True):
                with self.subTest(name=name, camera=camera):
                    saved = getattr(self.native, name)
                    setattr(self.native, name, None)
                    try:
                        with self.assertRaises(CapabilityError):
                            self.render(bundle_audio=True, bundle_camera=camera)
                    finally:
                        setattr(self.native, name, saved)
        self.assertEqual(Scene.constructions, [])
        self.assertFalse(self.directory.exists())

    def test_audio_checkpoint_resumes_only_failed_jobs_and_retains_metadata(self):
        self.failure = ValueError("narration decode failed")
        with self.assertRaises(batch.BatchRenderError) as caught:
            self.render(bundle_audio=True, bundle_camera=True,
                        checkpoint=self.checkpoint, resume_key="source-v1")
        first = caught.exception.result.outcomes[0].result
        self.assertEqual(caught.exception.result.counts["failed"], 1)
        saved_bytes = first.destination.read_bytes()
        self.failure = None
        self.calls.clear()
        Scene.constructions.clear()
        result = self.render(bundle_audio=True, bundle_camera=True,
                             checkpoint=self.checkpoint, resume=True, resume_key="source-v1")
        self.assertEqual([name for name, _ in self.calls], ["Second"])
        self.assertEqual(Scene.constructions, [("Second", {})])
        self.assertEqual(result.outcomes[0].result.as_dict(), first.as_dict())
        self.assertEqual(first.destination.read_bytes(), saved_bytes)
        self.assertTrue(result.ok)

    def test_checkpoint_identity_binds_audio_mode_and_all_audio_options(self):
        self.render(bundle_audio=True, checkpoint=self.checkpoint, resume_key="v1")
        original = self.checkpoint.read_bytes()
        variants = [{"bundle_audio": False}]
        variants.extend({"bundle_audio": True, "bundle_audio_options": {name: value}}
                        for name, value in (("audio_sample_rate", 44_100), ("audio_channels", 1),
                                            ("audio_threads", 2), ("max_audio_bytes", 8192)))
        self.calls.clear()
        for options in variants:
            with self.subTest(options=options), self.assertRaisesRegex(ValueError, "plan|options"):
                self.render(checkpoint=self.checkpoint, resume=True, resume_key="v1", **options)
            self.assertEqual(self.checkpoint.read_bytes(), original)
        self.assertEqual(self.calls, [])

    def test_explicit_defaults_can_resume_implicit_audio_defaults(self):
        self.render(bundle_audio=True, checkpoint=self.checkpoint, resume_key="v1")
        self.calls.clear()
        result = self.render(bundle_audio=True, bundle_audio_options={
            "audio_sample_rate": 48_000, "audio_channels": 2,
            "audio_threads": 1, "max_audio_bytes": 64 * 1024 * 1024},
            checkpoint=self.checkpoint, resume=True, resume_key="v1")
        self.assertTrue(result.ok)
        self.assertEqual(self.calls, [])

    def test_no_cue_audio_export_reuses_picture_only_receipts(self):
        self.silent = True
        first = self.render(bundle_audio=True, checkpoint=self.checkpoint, resume_key="v1")
        self.calls.clear()
        resumed = self.render(bundle_audio=True, checkpoint=self.checkpoint, resume=True, resume_key="v1")
        self.assertEqual(first.as_dict(), resumed.as_dict())
        self.assertIsNone(resumed.outcomes[0].result.soundtrack)
        self.assertEqual(self.calls, [])

    def test_changed_artifact_is_refused_without_reconstruction_or_overwrite(self):
        first = self.render(bundle_audio=True, checkpoint=self.checkpoint, resume_key="v1")
        path = first.outcomes[0].destination
        changed = b"!" + path.read_bytes()[1:]
        path.write_bytes(changed)
        self.calls.clear()
        with self.assertRaisesRegex(ValueError, "modified"):
            self.render(bundle_audio=True, checkpoint=self.checkpoint, resume=True, resume_key="v1")
        self.assertEqual(self.calls, [])
        self.assertEqual(path.read_bytes(), changed)

    def test_keep_going_and_interrupts_preserve_audio_receipts(self):
        self.failure = ValueError("decode")
        result = self.render(bundle_audio=True, continue_on_error=True)
        self.assertEqual([row.status for row in result.outcomes], ["succeeded", "failed"])
        self.assertIsNotNone(result.outcomes[0].result.soundtrack)
        self.directory = self.root / "interrupted"
        self.failure = KeyboardInterrupt()
        with self.assertRaises(KeyboardInterrupt) as caught:
            self.render(bundle_audio=True, continue_on_error=True)
        partial = caught.exception.render_batch_result
        self.assertEqual([row.status for row in partial.outcomes], ["succeeded", "cancelled"])
        self.assertIsNotNone(partial.outcomes[0].result.soundtrack)

    def test_destination_collision_refuses_before_first_export(self):
        self.directory.mkdir()
        occupied = self.directory / "Second.fmtl"
        occupied.write_bytes(b"another writer")
        with self.assertRaises(FileExistsError):
            self.render(bundle_audio=True)
        self.assertEqual(self.calls, [])
        self.assertEqual(occupied.read_bytes(), b"another writer")


class AudioReceiptProtocol(unittest.TestCase):
    def receipt(self, *, camera=False, audio=True):
        return BundleExportResult(Path.cwd() / "scene.fmtl", 12, 2, 2048, "a" * 64,
                                  24, (64, 36), camera,
                                  BundleSoundtrackInfo(32_000, 1, 16) if audio else None).as_dict()

    def observed_receipt(self, *, external=True):
        data = self.receipt()
        metadata = audio_receipt_metadata({"audio_ffmpeg": True, "audio_sample_rate": 32_000,
                                          "audio_channels": 1})
        metadata["audio_inputs"] = list(metadata["audio_inputs"])
        metadata["ffmpeg_invocations"] = []
        if external:
            metadata["audio_inputs"][0].update(container="flac", decoder="ffmpeg", decoder_sha256="c" * 64)
            metadata["ffmpeg_invocations"] = [{
                "tool_path": "/decoder/ffmpeg", "tool_sha256": "c" * 64,
                "tool_version": "ffmpeg version protocol-fixture", "bound_tool_path": "/cleaned/job/ffmpeg",
                "process_mechanism": "scripted.process_runner", "process_policy_version": 1,
                "native_image": {"format": "elf64", "architecture": "x86_64",
                                 "file_bytes": 4096, "policy_version": 1},
                "encoder": "pcm_f32le", "hardware_encoder_probe": None,
                "argv": ["-i", "/cleaned/job/source.audio", "-c:a", "pcm_f32le", "/cleaned/job/decoded.wav"],
            }]
        metadata["audio_inputs"].append(deepcopy(metadata["audio_inputs"][0]))
        data.update(metadata)
        return data

    def audio_plan(self, *, opted_in=True, budget=8192):
        return {"bundle_camera": False, "fps": 24, "resolution": (64, 36),
                "bundle_limits": {"max_frames": 100, "max_output_bytes": 4096},
                "bundle_audio": True, "bundle_audio_options": {
                    "audio_sample_rate": 32_000, "audio_channels": 1,
                    "max_audio_bytes": budget, "audio_ffmpeg": opted_in}}

    def memory_receipt(self, channels=6):
        data = self.observed_receipt(external=False)
        for item in data["audio_inputs"]:
            item.update(path=None, source_kind="memory-wav", channels=channels,
                        source="memory:sha256:" + item["source_sha256"])
        return data

    def test_decoder_observations_round_trip_without_reopening_sources(self):
        for external in (False, True):
            with self.subTest(external=external):
                data = self.observed_receipt(external=external)
                restored = restore_bundle_receipt(data, options=self.audio_plan())
                self.assertEqual(restored.as_dict(), data)
                self.assertEqual(len(restored.audio_inputs), 2)
                self.assertEqual(len(restored.ffmpeg_invocations), int(external))
                data["audio_inputs"][0]["source_sha256"] = "d" * 64
                self.assertEqual(restored.audio_inputs[0]["source_sha256"], "a" * 64)
                encoded = restored.as_dict()
                encoded["ffmpeg_limits"]["max_log_bytes"] = 1
                self.assertEqual(restored.ffmpeg_limits["max_log_bytes"], 1024)
        plain = self.receipt(audio=False)
        self.assertEqual(restore_bundle_receipt(plain, options=self.audio_plan()).as_dict(), plain)

    def test_alias_paths_and_high_source_sample_rates_preserve_valid_observations(self):
        data = self.observed_receipt()
        data["audio_inputs"][0]["path"] = "/audio/./voice.flac"
        data["audio_inputs"][1]["path"] = "/audio/voice.flac"
        for item in data["audio_inputs"]:
            item["sample_rate"] = (1 << 32) - 1
        restored = restore_bundle_receipt(data, options=self.audio_plan())
        self.assertEqual(restored.as_dict(), data)
        self.assertEqual(len(restored.ffmpeg_invocations), 1)

    def test_surround_source_observations_preserve_the_mono_output_contract(self):
        for channels in (6, 8):
            for external in (False, True):
                data = self.observed_receipt(external=external)
                for item in data["audio_inputs"]:
                    item["channels"] = channels
                with self.subTest(channels=channels, external=external):
                    restored = restore_bundle_receipt(data, options=self.audio_plan())
                    self.assertEqual(restored.as_dict(), data)
                    self.assertEqual(restored.soundtrack.channels, 1)
                    self.assertEqual(set(restored.audio_inputs[0]), {
                        "path", "source_sha256", "pcm_sha256", "container", "sample_rate",
                        "channels", "sample_frames", "decoder", "decoder_sha256"})

    def test_memory_sources_round_trip_the_existing_receipt_variant(self):
        for channels in (1, 2, 6, 8):
            data = self.memory_receipt(channels)
            with self.subTest(channels=channels):
                restored = restore_bundle_receipt(data, options=self.audio_plan())
                self.assertEqual(restored.as_dict(), data)
                self.assertEqual(restored.ffmpeg_invocations, ())
                data["audio_inputs"][0]["source"] = "mutated"
                self.assertEqual(restored.audio_inputs[0]["source"], "memory:sha256:" + "a" * 64)

    def test_memory_identity_cannot_alias_a_file_path(self):
        data = self.memory_receipt()
        file = data["audio_inputs"][1]
        file["path"] = file.pop("source")
        file.pop("source_kind")
        file.update(source_sha256="d" * 64, pcm_sha256="e" * 64)
        restored = restore_bundle_receipt(data, options=self.audio_plan())
        self.assertEqual(restored.as_dict(), data)

    def test_memory_identity_and_source_width_admission_remain_strict(self):
        for change in ({"path": "source.wav"}, {"source_kind": "file"},
                       {"source": "memory:sha256:" + "d" * 64}, {"source": []},
                       {"container": "flac"}, {"decoder": "ffmpeg", "decoder_sha256": "c" * 64},
                       {"decoder_sha256": "c" * 64}, {"channel_mask": 0x3f},
                       {"channels": True}, {"channels": 0}, {"channels": 9}):
            data = self.memory_receipt()
            data["audio_inputs"][0].update(change)
            with self.subTest(change=change), self.assertRaises(ValueError):
                restore_bundle_receipt(data, options=self.audio_plan())
        for field in ("path", "source", "source_kind"):
            data = self.memory_receipt()
            data["audio_inputs"][0].pop(field)
            with self.subTest(missing=field), self.assertRaises(ValueError):
                restore_bundle_receipt(data, options=self.audio_plan())
        data = self.memory_receipt()
        data["audio_inputs"][1]["pcm_sha256"] = "d" * 64
        with self.assertRaisesRegex(ValueError, "inconsistent"):
            restore_bundle_receipt(data, options=self.audio_plan())
        # The final mono PCM fits; its eight-channel decoded source does not.
        with self.assertRaisesRegex(ValueError, "decoded source"):
            restore_bundle_receipt(self.memory_receipt(8), options=self.audio_plan(budget=128))

    def test_invalid_decoder_observations_and_missing_capability_are_refused(self):
        for mutate in (
            lambda data: data.pop("ffmpeg_limits"),
            lambda data: data["audio_inputs"][0].update(container=[]),
            lambda data: data["audio_inputs"][0].update(source_sha256="Z" * 64),
            lambda data: data["audio_inputs"][1].update(pcm_sha256="d" * 64),
            lambda data: data["audio_inputs"][0].update(channels=True),
            lambda data: data["audio_inputs"][0].update(decoder_sha256="d" * 64),
            lambda data: data.update(ffmpeg_invocations=[]),
            lambda data: data["ffmpeg_invocations"].append(deepcopy(data["ffmpeg_invocations"][0])),
            lambda data: data["ffmpeg_invocations"][0].update(process_mechanism={}),
            lambda data: data["ffmpeg_invocations"][0]["native_image"].update(architecture=[]),
            lambda data: data["ffmpeg_invocations"][0].update(encoder="aac"),
            lambda data: data["ffmpeg_invocations"][0].update(argv=["bad\0argument"]),
            lambda data: data["ffmpeg_limits"].update(max_log_bytes=True),
            lambda data: data["ffmpeg_limits"].update(timeout_nanoseconds=1_000_000_000),
        ):
            data = self.observed_receipt()
            mutate(data)
            with self.subTest(data=data), self.assertRaises(ValueError):
                restore_bundle_receipt(data, options=self.audio_plan())
        with self.assertRaisesRegex(ValueError, "capability"):
            restore_bundle_receipt(self.observed_receipt(), options=self.audio_plan(opted_in=False))
        with self.assertRaisesRegex(ValueError, "missing"):
            restore_bundle_receipt(self.receipt(), options=self.audio_plan())
        oversized = self.observed_receipt()
        oversized["soundtrack"]["sample_frames"] = 4
        with self.assertRaisesRegex(ValueError, "decoded source"):
            restore_bundle_receipt(oversized, options=self.audio_plan(budget=16))

    def test_all_picture_camera_audio_receipts_round_trip_without_certification(self):
        for camera in (False, True):
            for audio in (False, True):
                with self.subTest(camera=camera, audio=audio):
                    data = self.receipt(camera=camera, audio=audio)
                    self.assertEqual(restore_bundle_receipt(data).as_dict(), data)
                    self.assertIs(restore_bundle_receipt(data).as_dict()["certified_source"], False)

    def test_malformed_soundtrack_metadata_and_envelopes_are_refused(self):
        invalid = []
        for name, values in {"sample_rate": (0, True, 384_001, 32_000.0),
                             "channels": (0, 3, True), "sample_frames": (-1, True, 1 << 63)}.items():
            for value in values:
                data = self.receipt()
                data["soundtrack"][name] = value
                invalid.append(data)
        for mutate in (
            lambda data: data.update(fmtl_minor=1), lambda data: data.update(fmtl_minor=True),
            lambda data: data.update(camera_track=False), lambda data: data.update(soundtrack=None),
            lambda data: data["soundtrack"].update(extra=1),
            lambda data: data["soundtrack"].pop("channels"),
            lambda data: data.update(bytes=16), lambda data: data.pop("soundtrack"),
        ):
            data = self.receipt()
            mutate(data)
            invalid.append(data)
        for data in invalid:
            with self.subTest(data=data), self.assertRaises(ValueError):
                restore_bundle_receipt(data)

    def test_audio_plan_must_admit_receipt_layout_and_pcm_size(self):
        options = {"bundle_camera": False, "fps": 24, "resolution": (64, 36),
                   "bundle_limits": {"max_frames": 100, "max_output_bytes": 4096},
                   "bundle_audio": True, "bundle_audio_options": {
                       "audio_sample_rate": 32_000, "audio_channels": 1,
                       "audio_threads": 1, "max_audio_bytes": 1024}}
        data = self.receipt()
        self.assertEqual(restore_bundle_receipt(data, options=options).soundtrack.sample_frames, 16)
        for change in ({"bundle_audio": False}, {"bundle_audio_options": {
            **options["bundle_audio_options"], "audio_sample_rate": 48_000}},
            {"bundle_audio_options": {**options["bundle_audio_options"], "audio_channels": 2}},
            {"bundle_audio_options": {**options["bundle_audio_options"], "max_audio_bytes": 32}}):
            with self.subTest(change=change), self.assertRaises(ValueError):
                restore_bundle_receipt(data, options={**options, **change})


if __name__ == "__main__":
    unittest.main()
