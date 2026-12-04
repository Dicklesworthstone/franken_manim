"""Host asset resolution without a compiled extension or network access.

Run the actual bootstrap find_file body. Only its native certification query
is supplied by this harness; Python certification uses the real recorder.
"""
from __future__ import annotations

import ast
from concurrent.futures import ThreadPoolExecutor
from contextvars import Context
import os
from pathlib import Path
import re
import sys
import tempfile
import threading
import unittest

PYTHON = Path(__file__).resolve().parents[1] / "python"
sys.path.insert(0, str(PYTHON))

from fmn_python import asset_resolver
from fmn_python import effect_audit


class CapabilityError(RuntimeError):
    pass


def bootstrap_find_file():
    path = PYTHON / "manimlib_bootstrap.py"
    tree = ast.parse(path.read_text(), filename=str(path))
    definitions = [node for node in ast.walk(tree)
                   if isinstance(node, ast.FunctionDef) and node.name == "find_file"]
    if len(definitions) != 1:
        raise AssertionError("expected the one production find_file definition")
    namespace = {"_re": re, "_os": os, "_pathlib": __import__("pathlib"),
                 "_CapabilityError": CapabilityError,
                 "_native_certification_active": lambda: False}
    exec(compile(ast.Module(body=definitions, type_ignores=[]), str(path), "exec"), namespace)
    return namespace["find_file"], namespace


class AssetResolutionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.find_file, cls.namespace = bootstrap_find_file()

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="fmn host assets ")
        self.root = Path(self.directory.name)
        self.image = self.root / "image.png"
        self.other = self.root / "other.png"
        self.image.write_bytes(b"decoder remains the consumer's responsibility")
        self.other.write_bytes(b"another host asset")
        self.url = "https://example.invalid/image.png?version=2#asset"
        self.namespace["_native_certification_active"] = lambda: False
        self.addCleanup(self.directory.cleanup)

    def lookup(self, *args, **kwargs):
        return type(self).find_file(*args, **kwargs)

    def test_no_resolver_keeps_the_named_capability_refusal(self):
        with self.assertRaisesRegex(CapabilityError, "AssetFetcher"):
            self.lookup(self.url)

    def test_scoped_host_path_reaches_the_actual_find_file_branch(self):
        calls = []
        def resolve(url):
            calls.append(url)
            return self.image
        with asset_resolver(resolve):
            self.assertEqual(self.lookup(self.url), self.image)
        self.assertEqual(calls, [self.url])
        with self.assertRaisesRegex(CapabilityError, "AssetFetcher"):
            self.lookup(self.url)

    def test_local_search_and_missing_file_behavior_do_not_call_the_host(self):
        def unexpected(url):
            raise AssertionError("local lookup called a URL resolver: " + url)
        with asset_resolver(unexpected):
            self.assertEqual(self.lookup(self.image), self.image)
            self.assertEqual(self.lookup("image", [self.root], [".jpg", ".png"]), self.image)
            with self.assertRaisesRegex(OSError, "absent not Found"):
                self.lookup("absent", [self.root], [".png"])

    def test_nested_scopes_restore_after_an_exception(self):
        with asset_resolver(lambda url: self.image):
            with self.assertRaisesRegex(LookupError, "body failed"):
                with asset_resolver(lambda url: self.other):
                    self.assertEqual(self.lookup(self.url), self.other)
                    raise LookupError("body failed")
            self.assertEqual(self.lookup(self.url), self.image)

    def test_separate_context_does_not_inherit_a_registered_host(self):
        with asset_resolver(lambda url: self.image):
            with self.assertRaisesRegex(CapabilityError, "AssetFetcher"):
                Context().run(self.lookup, self.url)
            self.assertEqual(self.lookup(self.url), self.image)

    def test_concurrent_threads_keep_independent_resolvers(self):
        barrier = threading.Barrier(2, timeout=10)
        def lookup(path):
            with asset_resolver(lambda url: path):
                barrier.wait()
                return self.lookup(self.url)
        with asset_resolver(lambda url: self.root / "wrong-thread"):
            with ThreadPoolExecutor(max_workers=2) as pool:
                futures = [pool.submit(lookup, path) for path in (self.image, self.other)]
                self.assertEqual([future.result() for future in futures], [self.image, self.other])

    def test_noncallable_registration_is_rejected(self):
        for value in (None, self.image, {}, 7):
            with self.subTest(value=value), self.assertRaises(TypeError):
                with asset_resolver(value):
                    self.fail("noncallable resolver was accepted")

    def test_urls_network_paths_and_invalid_results_are_rejected(self):
        for value in ("https://example.invalid/again.png", "file:///tmp/image.png",
                      "data:image/png;base64,AAAA", "//server/share/image.png",
                      "\\\\server\\share\\image.png", "", "bad\0path", None, 3):
            with self.subTest(value=value), asset_resolver(lambda url: value):
                with self.assertRaises((TypeError, ValueError)):
                    self.lookup(self.url)

    def test_missing_and_directory_results_are_not_assets(self):
        with asset_resolver(lambda url: self.root / "missing.png"):
            with self.assertRaises(FileNotFoundError):
                self.lookup(self.url)
        with asset_resolver(lambda url: self.root):
            with self.assertRaises(IsADirectoryError):
                self.lookup(self.url)

    @unittest.skipUnless(hasattr(os, "mkfifo"), "requires a special-file fixture")
    def test_special_file_is_refused_before_a_consumer_can_block_opening_it(self):
        fifo = self.root / "pipe"
        os.mkfifo(fifo)
        with asset_resolver(lambda url: fifo):
            with self.assertRaisesRegex(ValueError, "regular file"):
                self.lookup(self.url)

    def test_path_protocol_runs_once_and_retains_authored_errors(self):
        calls = []
        image = self.image
        class HostPath:
            def __fspath__(self):
                calls.append("path")
                return os.fsencode(image)
        with asset_resolver(lambda url: HostPath()):
            self.assertEqual(self.lookup(self.url), self.image)
        self.assertEqual(calls, ["path"])
        failure = OSError("host file acquisition failed")
        def fail(url):
            raise failure
        with asset_resolver(fail):
            with self.assertRaises(OSError) as caught:
                self.lookup(self.url)
        self.assertIs(caught.exception, failure)

    def test_recursive_resolution_refuses_and_restores_the_scope(self):
        recurse = True
        def resolve(url):
            return self.lookup(url) if recurse else self.image
        with asset_resolver(resolve):
            with self.assertRaisesRegex(CapabilityError, "recursive"):
                self.lookup(self.url)
            recurse = False
            self.assertEqual(self.lookup(self.url), self.image)

    def test_missing_or_malformed_native_query_fails_closed(self):
        calls = []
        with asset_resolver(lambda url: calls.append(url) or self.image):
            for query in (None, False, lambda: 0, lambda: None):
                with self.subTest(query=query):
                    self.namespace["_native_certification_active"] = query
                    with self.assertRaisesRegex(CapabilityError, "certification-state query"):
                        self.lookup(self.url)
        self.assertEqual(calls, [])

    def test_active_native_certification_refuses_before_calling_the_host(self):
        calls = []
        self.namespace["_native_certification_active"] = lambda: True
        with asset_resolver(lambda url: calls.append(url) or self.image):
            with self.assertRaisesRegex(CapabilityError, "certified rendering"):
                self.lookup(self.url)
        self.assertEqual(calls, [])

    def test_real_python_certification_refuses_before_calling_the_host(self):
        calls = []
        recorder = effect_audit.begin()
        try:
            self.assertTrue(effect_audit.certification_active())
            with asset_resolver(lambda url: calls.append(url) or self.image):
                with self.assertRaisesRegex(CapabilityError, "certified rendering"):
                    self.lookup(self.url)
        finally:
            recorder.stop()
        self.assertEqual(calls, [])

    def test_callback_cannot_hand_an_asset_to_a_newly_started_capture(self):
        recorders = []
        def resolve(url):
            recorders.append(effect_audit.begin())
            return self.image
        try:
            with asset_resolver(resolve):
                with self.assertRaisesRegex(CapabilityError, "certified rendering"):
                    self.lookup(self.url)
        finally:
            for recorder in recorders:
                recorder.stop()

    def test_path_protocol_cannot_hand_an_asset_to_a_newly_started_capture(self):
        recorders = []
        image = self.image
        class HostPath:
            def __fspath__(self):
                recorders.append(effect_audit.begin())
                return str(image)
        try:
            with asset_resolver(lambda url: HostPath()):
                with self.assertRaisesRegex(CapabilityError, "certified rendering"):
                    self.lookup(self.url)
            self.assertEqual(len(recorders), 1, "the path protocol must run exactly once")
        finally:
            for recorder in recorders:
                recorder.stop()


if __name__ == "__main__":
    unittest.main()
