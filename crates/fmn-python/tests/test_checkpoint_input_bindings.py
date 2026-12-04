"""Declared input files bind actual batch publication/recovery decisions.

The existing render-owner fixture writes byte artifacts. Production batch
planning, journal locking, hashing, publication and recovery run unchanged;
native PNG-producing coverage lives in the portal console acceptance harness.
"""
import dataclasses
import hashlib
import itertools
import json
import os
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import test_batch_checkpoint_helpers as fixtures
import test_parallel_checkpoint as process_fixtures
from fmn_python import batch_checkpoint as bindings


def publish_with_input_drift(job):
    row = process_fixtures.publish_worker(job)
    (Path(job["source"]).parent / "behavior.json").write_text('{"edited": true}')
    return row


def publish_with_observed_drift(job):
    row = process_fixtures.publish_worker(job)
    # The worker observed a changed file before the parent, but it has already
    # changed back. The receipt must survive; its old input plan must not gain
    # a successful completion during the parent's exception drain/retry.
    row["_checkpoint_inputs_error"] = "declared input changed during worker execution"
    return row


class CheckpointInputBindingsTests(unittest.TestCase):
    def setUp(self):
        self.case = fixtures.CheckpointTests("test_complete_resume_does_not_execute_scenes")
        self.case.setUp()
        self.addCleanup(self.case.doCleanups)
        self.input = self.case.root / "palette.txt"
        self.input.write_bytes(b"red")
        self.after_publish = None
        renderer = patch.object(fixtures.batch, "render_scene", self.render_input)
        renderer.start()
        self.addCleanup(renderer.stop)

    def render_input(self, scene, destination, **options):
        receipt = self.case.fake_render(scene, destination, **options)
        data = destination.read_bytes() + b":" + self.input.read_bytes()
        destination.write_bytes(data)
        receipt = dataclasses.replace(receipt, bytes=len(data), digest=hashlib.sha256(data).hexdigest())
        if self.after_publish is not None:
            self.after_publish()
        return receipt

    def run_batch(self, **options):
        return self.case.run_batch(checkpoint_inputs=[self.input], **options)

    def test_changed_declared_input_refuses_reuse_before_execution_or_observers(self):
        first = self.run_batch()
        saved = {outcome.destination: outcome.destination.read_bytes() for outcome in first.outcomes}
        self.input.write_bytes(b"blue")
        self.case.calls.clear()
        observed = []
        with self.assertRaisesRegex(ValueError, "checkpoint.*input|checkpoint.*plan"):
            self.run_batch(resume=True, on_result=observed.append)
        self.assertEqual(self.case.calls, [])
        self.assertEqual(observed, [])
        self.assertEqual(saved, {path: path.read_bytes() for path in saved})

    def test_same_content_reuses_after_timestamp_change(self):
        first = self.run_batch()
        self.input.write_bytes(b"red")
        self.case.calls.clear()
        second = self.run_batch(resume=True)
        self.assertEqual(first.as_dict(), second.as_dict())
        self.assertEqual(self.case.calls, [])

    def test_drift_after_publication_retains_receipt_without_journaling_success(self):
        self.after_publish = lambda: self.input.write_bytes(b"blue")
        with self.assertRaisesRegex(ValueError, "checkpoint.*input") as caught:
            self.run_batch()
        report = caught.exception.render_batch_result
        self.assertEqual([row.status for row in report.outcomes], ["succeeded", "not_run", "not_run"])
        self.assertTrue(report.outcomes[0].destination.read_bytes().endswith(b":red"))
        self.assertEqual([row["status"] for row in self.case.document()["outcomes"]],
                         ["not_run", "not_run", "not_run"])

    def test_observer_drift_stops_before_the_next_constructor(self):
        def observer(_outcome):
            self.input.write_bytes(b"blue")

        with self.assertRaisesRegex(ValueError, "checkpoint.*input") as caught:
            self.run_batch(on_result=observer, continue_on_error=True)
        self.assertEqual(self.case.calls, [fixtures.First])
        self.assertEqual(caught.exception.render_batch_result.counts["succeeded"], 1)
        self.assertEqual([row["status"] for row in self.case.document()["outcomes"]],
                         ["succeeded", "not_run", "not_run"])


class ProcessCheckpointInputBindingsTests(unittest.TestCase):
    def setUp(self):
        self.case = process_fixtures.ParallelCheckpointTests()
        self.case.setUp()
        self.addCleanup(self.case.tearDown)
        self.input = self.case.root / "behavior.json"

    def run_batch(self, **options):
        return self.case.render(checkpoint_inputs=[self.input], workers=1, **options)

    def test_process_resume_checks_inputs_before_reusing_or_observing(self):
        first = self.run_batch()
        before = self.case.counts()
        self.case.behavior(Later="fail")
        observed = []
        with self.assertRaisesRegex(ValueError, "checkpoint.*input|checkpoint.*plan"):
            self.run_batch(resume=True, on_result=observed.append)
        self.assertEqual(self.case.counts(), before)
        self.assertEqual(observed, [])
        self.case.behavior()
        restored = self.run_batch(resume=True)
        self.assertEqual(restored.reused, tuple(self.case.names))
        self.assertEqual([row.result.as_dict() for row in restored.outcomes],
                         [row.result.as_dict() for row in first.outcomes])
        self.assertEqual(self.case.counts(), before)

    def test_process_observer_mutation_stops_further_admission(self):
        def observer(_outcome):
            self.case.behavior(Later="fail")

        with self.assertRaisesRegex(ValueError, "checkpoint.*input") as caught:
            self.run_batch(on_result=observer)
        self.assertEqual(self.case.counts(), [1, 0, 0])
        self.assertEqual(caught.exception.render_batch_result.outcomes[0].status, "succeeded")
        self.assertEqual([row["status"] for row in self.case.document()["outcomes"]],
                         ["succeeded", "not_run", "not_run"])

    def test_process_publication_drift_keeps_receipt_without_checkpointing_it(self):
        self.case.parallel._render_source_job = publish_with_input_drift
        with self.assertRaisesRegex(ValueError, "checkpoint.*input") as caught:
            self.run_batch()
        report = caught.exception.render_batch_result
        self.assertEqual([row.status for row in report.outcomes], ["succeeded", "not_run", "not_run"])
        self.assertTrue(report.outcomes[0].destination.is_file())
        self.assertEqual([row["status"] for row in self.case.document()["outcomes"]],
                         ["not_run", "not_run", "not_run"])

    def test_worker_drift_stays_latched_when_files_are_restored_before_receipt(self):
        self.case.parallel._render_source_job = publish_with_observed_drift
        with self.assertRaisesRegex(ValueError, "checkpoint.*input") as caught:
            self.run_batch()
        self.assertEqual(caught.exception.render_batch_result.outcomes[0].status, "succeeded")
        self.assertEqual(self.input.read_text(), "{}")
        self.assertEqual([row["status"] for row in self.case.document()["outcomes"]],
                         ["not_run", "not_run", "not_run"])


class InputBindingOwnerTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.input = self.root / "input.txt"
        self.input.write_bytes(b"red")

    def test_parent_alias_retarget_is_detected_and_stays_latched_after_restore(self):
        first, second = self.root / "first", self.root / "second"
        first.mkdir()
        second.mkdir()
        for directory in (first, second):
            (directory / "input.txt").write_bytes(b"same bytes")
        alias = self.root / "alias"
        try:
            alias.symlink_to(first, target_is_directory=True)
        except (OSError, NotImplementedError) as error:
            self.skipTest(str(error))
        frozen = bindings._checkpoint_inputs([alias / "input.txt"])
        transported = bindings._CheckpointInputs.from_manifest(frozen.as_manifest())
        alias.rename(self.root / "old-alias")
        alias.symlink_to(second, target_is_directory=True)
        for owner in (frozen, transported):
            with self.assertRaisesRegex(ValueError, "redirected"):
                owner.verify()
        alias.rename(self.root / "changed-alias")
        (self.root / "old-alias").rename(alias)
        for owner in (frozen, transported):
            with self.assertRaisesRegex(ValueError, "redirected"):
                owner.verify()
        self.assertEqual(bindings._checkpoint_inputs([alias / "input.txt"]).as_manifest(),
                         frozen.as_manifest())

    def test_admission_refuses_special_files_and_finite_resource_overruns(self):
        with self.assertRaises(FileNotFoundError):
            bindings._checkpoint_inputs([self.root / "missing"])
        with self.assertRaisesRegex(ValueError, "regular file"):
            bindings._checkpoint_inputs([self.root])
        if hasattr(os, "mkfifo"):
            fifo = self.root / "fifo"
            os.mkfifo(fifo)
            with self.assertRaisesRegex(ValueError, "regular file"):
                bindings._checkpoint_inputs([fifo])
        with patch.object(bindings, "_regular_file", side_effect=AssertionError("must not read")):
            with self.assertRaisesRegex(ValueError, "file budget"):
                bindings._checkpoint_inputs(itertools.repeat(self.input, 4097))
        with patch.object(bindings, "_MAX_INPUT_BYTES", 2):
            with self.assertRaisesRegex(ValueError, "byte budget"):
                bindings._checkpoint_inputs([self.input])

    def test_cancelled_admission_does_not_evaluate_declared_paths(self):
        from fmn_python.cancellation import BatchCancelled, CancellationToken
        token = CancellationToken()
        token.cancel()

        class UnreadablePath:
            def __fspath__(self):
                raise AssertionError("cancelled input admission evaluated a path")

        with self.assertRaises(BatchCancelled):
            bindings._checkpoint_inputs([UnreadablePath()], cancellation=token)


class SourceWorkerInputBindingsTests(unittest.TestCase):
    def setUp(self):
        import test_source_job_variants_protocol as variants
        self.variants = variants
        self.case = variants.SourceVariantTests()
        self.case.setUp()
        self.addCleanup(self.case.doCleanups)
        self.input = self.case.root / "palette.txt"
        self.input.write_text("red")

    def run_batch(self):
        return self.case.recovery([self.variants.SourceRenderJob("one", "Lesson")],
            checkpoint_inputs=[self.input], workers=1, continue_on_error=True)

    def test_import_time_drift_refuses_before_the_scene_constructor(self):
        self.case.source.write_text(self.variants.SOURCE + '\n(root / "palette.txt").write_text("blue")\n')
        with self.assertRaisesRegex(ValueError, "checkpoint.*input") as caught:
            self.run_batch()
        self.assertEqual(self.case.counts("one"), [0])
        self.assertEqual(caught.exception.render_batch_result.outcomes[0].status, "failed")
        self.assertFalse(self.case.output.exists())

    def test_worker_verification_retains_the_actual_published_receipt(self):
        self.case.source.write_text(self.variants.SOURCE + '''
original_run = Lesson.run
def change_input(self):
    original_run(self)
    self.values["palette"] = (root / "palette.txt").read_text()
    (root / "palette.txt").write_text("blue")
Lesson.run = change_input
''')
        with self.assertRaisesRegex(ValueError, "checkpoint.*input") as caught:
            self.run_batch()
        outcome = caught.exception.render_batch_result.outcomes[0]
        self.assertEqual(outcome.status, "succeeded")
        self.assertEqual(self.case.values("one")["palette"], "red")
        self.assertEqual(outcome.result.bytes, outcome.destination.stat().st_size)
        self.assertEqual(json.loads(self.case.checkpoint.read_text())["outcomes"][0]["status"], "not_run")


class ByteRecording:
    """Only the native capture boundary is replaced, with named nonmedia bytes."""
    def __init__(self, scene, destination, *, format, resolution, fps, threads, **_options):
        self.scene, self.destination = scene, Path(destination)
        self.format, self.resolution, self.fps, self.threads = format, resolution, fps, threads
        self.seed, self.result, self.artifact_published = 7, None, False
        self.aborted = False

    def _check_owner(self):
        pass

    def __enter__(self):
        self.start_frame = self.scene.frame
        return self

    def __exit__(self, kind, error, traceback):
        if error is None and not self.aborted:
            from fmn_python.rendering import RenderResult
            self.end_frame = self.scene.frame
            data = b"NOT-MEDIA declared-input clip"
            with self.destination.open("xb") as stream:
                stream.write(data)
            self.result = RenderResult(self.destination, self.format, self.resolution, self.fps,
                self.threads, "byte-fixture", len(data), hashlib.sha256(data).hexdigest(), 1, None, 7)
            self.artifact_published = True
            self.scene.on_publish()
        return False

    def abort(self):
        self.aborted = True


class ClipInputBindingsTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.input = self.root / "input.txt"
        self.input.write_bytes(b"red")

    def test_live_clip_drift_retains_receipt_and_refuses_unrecorded_output_on_retry(self):
        from fmn_python import subdivision
        from fmn_python.clip_checkpoint import ResumableSubdivisionSession
        native = SimpleNamespace(_portal_scene_clock=lambda scene: (8, scene.frame), EndScene=type("EndScene", (Exception,), {}))
        scene = SimpleNamespace(frame=0, num_plays=0, file_writer=SimpleNamespace(),
                                on_publish=lambda: self.input.write_bytes(b"blue"))
        options = dict(checkpoint=self.root / "clips.json", resume=False, resume_key="v1",
            checkpoint_inputs=[self.input], format="y4m", resolution=(64, 36), fps=8, threads=1, _native=native)
        destination = self.root / "clips"
        with patch.object(subdivision, "RecordingSession", ByteRecording):
            owner = ResumableSubdivisionSession(scene, destination, **options)
            with self.assertRaisesRegex(ValueError, "checkpoint.*input"):
                with owner:
                    with owner._segment("wait") as segment:
                        segment.select(True)
                        scene.frame = 1
                        scene.num_plays = 1
            receipt = owner.partial_result
            self.assertFalse(receipt.completed)
            self.assertEqual(len(receipt.segments), 1)
            published = receipt.segments[0].render.destination
            original = published.read_bytes()
            self.assertEqual(json.loads((self.root / "clips.json").read_text())["segments"], [])
            self.input.write_bytes(b"red")
            scene.frame = scene.num_plays = 0
            retry = ResumableSubdivisionSession(scene, destination, **(options | {"resume": True}))
            with self.assertRaisesRegex(ValueError, "unrecorded"):
                with retry:
                    self.fail("an unrecorded published clip cannot be overwritten")
            self.assertEqual(published.read_bytes(), original)

    def test_paired_final_image_drift_retains_both_publications(self):
        import test_paired_clip_recovery_protocol as paired
        primary = paired.ClipPrimaryFixture(self.root, frames=1)
        primary._journal.inputs = bindings._checkpoint_inputs([self.input])
        primary.plan = primary._journal._bind_inputs(primary.plan)
        pair = paired.PairedClipRenderSession(primary, primary.destination.with_name("clips.png"),
            checkpoint=paired.final_checkpoint_path(primary._journal.path), resume=False)
        primary.scene.camera.on_commit = lambda _pending: self.input.write_bytes(b"blue")
        with patch.object(paired.rendering, "_positive_integer", paired.positive_integer, create=True):
            with self.assertRaisesRegex(ValueError, "checkpoint.*input") as caught:
                with pair:
                    primary.run()
        result = caught.exception.render_pair_result
        self.assertFalse(result.completed)
        self.assertTrue(result.primary.completed)
        self.assertIsNotNone(result.still)
        self.assertTrue(result.still.destination.is_file())
        self.assertIsNone(json.loads(pair._image_journal.path.read_text())["pair"])
        self.assertIsNone(primary._journal.lock)
        self.assertIsNone(pair._image_journal.lock)

if __name__ == "__main__":
    unittest.main()
