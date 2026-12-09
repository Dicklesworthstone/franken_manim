"""Crash-recoverable receipts for Python batches, not a render cache.

Only completed native publications may be reused. The caller's resume_key
identifies authored scene/asset inputs; optional checkpoint_inputs additionally
bind declared local file contents. These checks establish explicit artifact
reuse, not certified determinism or the complete meaning of Python source code.
"""
from __future__ import annotations

import hashlib
import itertools
import json
import math
import os
from pathlib import Path
import stat
import tempfile
from typing import Any

_SCHEMA = "fmn-python.batch-checkpoint"
_VERSION = 2
_MAX_BYTES = 32 * 1024 * 1024
_MAX_FILES = 200000
_MAX_INPUT_FILES = 4096
_MAX_INPUT_BYTES = 1024 * 1024 * 1024
_MAX_INPUT_METADATA_BYTES = 1024 * 1024


def _json(value: Any) -> bytes:
    return json.dumps(value, ensure_ascii=True, allow_nan=False,
                      sort_keys=True, separators=(",", ":")).encode("utf-8")


def _constructor_values(value: Any) -> Any:
    """Copy JSON values without losing Python type information to serialization.

    JSON would silently turn tuples into lists and non-string mapping keys into
    strings. Refuse those inputs (and custom subclasses), rather than record a
    different constructor invocation. Aliases have JSON value semantics: each
    occurrence owns a copy, so one scene cannot change a later admitted job.
    """
    active: set[int] = set()

    def visit(item):
        kind = type(item)
        if item is None or kind in (bool, int, str):
            return item
        if kind is float:
            if not math.isfinite(item):
                raise ValueError("checkpoint constructor inputs require finite JSON numbers")
            return item
        if kind not in (list, dict):
            raise TypeError("checkpoint constructor inputs require plain JSON values")
        if id(item) in active:
            raise ValueError("checkpoint constructor inputs cannot contain circular JSON values")
        active.add(id(item))
        try:
            if kind is list:
                return [visit(child) for child in item]
            if any(type(key) is not str for key in item):
                raise TypeError("checkpoint constructor inputs require JSON string keys")
            return {key: visit(child) for key, child in item.items()}
        finally:
            active.remove(id(item))

    try:
        return visit(value)
    except RecursionError as error:
        raise ValueError("checkpoint constructor inputs exceed JSON nesting depth") from error


def _scene_identity(scene):
    cls = scene if isinstance(scene, type) else type(scene)
    identity = {"module": cls.__module__, "qualname": cls.__qualname__}
    if any(not isinstance(value, str) or not value for value in identity.values()):
        raise ValueError("checkpoint scene identity requires a module and qualified class name")
    # Separate fields avoid collisions between module a.b / class C and
    # module a / nested class b.C. Undeclared inputs remain resume_key's job.
    return identity


def _signature(info):
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def _path_signature(info):
    # CPython 3.13.1 aliases Windows path ctime to birthtime, while fstat
    # reports change time. Compare birthtime across those interfaces, but
    # retain the full raw fstat signature for changes during a handle read.
    signature = _signature(info)
    if os.name == "nt":
        return (*signature[:4], info.st_birthtime_ns)
    return signature


def _open_regular(path: Path):
    """Refuse special files and links before opening, without a FIFO race hang."""
    before = path.lstat()
    if not stat.S_ISREG(before.st_mode):
        raise ValueError(f"checkpoint input must be a regular file: {path}")
    flags = (os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
             | getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_BINARY", 0))
    descriptor = os.open(path, flags)
    try:
        opened = os.fstat(descriptor)
        # ubs:ignore -- equality compares public filesystem stat tuples, never secret credentials.
        if not stat.S_ISREG(opened.st_mode) or _path_signature(opened) != _path_signature(before):
            raise ValueError(f"checkpoint input changed while opening: {path}")
        return os.fdopen(descriptor, "rb")
    except BaseException:
        os.close(descriptor)
        raise


def _regular_file(path: Path, *, max_bytes=None, cancellation=None, sequence_hash=None) -> dict[str, Any]:
    """Hash without admitting links, devices, or files changed during the read."""
    from .cancellation import _check_cancelled

    _check_cancelled(cancellation)
    with _open_regular(path) as stream:
        before = os.fstat(stream.fileno())
        if max_bytes is not None and before.st_size > max_bytes:
            raise ValueError("checkpoint inputs exceed their 1 GiB combined byte budget")
        if sequence_hash is not None:
            sequence_hash.update(before.st_size.to_bytes(8, "little"))
        digest, size = hashlib.sha256(), 0
        while chunk := stream.read(1024 * 1024):
            _check_cancelled(cancellation)
            digest.update(chunk)
            if sequence_hash is not None:
                sequence_hash.update(chunk)
            size += len(chunk)
            if max_bytes is not None and size > max_bytes:
                raise ValueError("checkpoint inputs grew past their 1 GiB combined byte budget")
        after = os.fstat(stream.fileno())
    current = path.lstat()
    # ubs:ignore -- equality compares public filesystem stat tuples, never secret credentials.
    if _signature(before) != _signature(after) or _path_signature(after) != _path_signature(current) or size != after.st_size:
        raise ValueError(f"checkpoint artifact changed while hashing: {path}")
    return {"bytes": size, "sha256": digest.hexdigest()}


class _CheckpointInputs:
    """Immutable declared file identities with a permanently latched refusal.

    This is a finite, explicit input assertion, not an automatic Python source
    closure. The same owner is retained from CLI admission through publication
    so a file changing and later changing back cannot clear an observed drift.
    """
    def __init__(self, files, *, cancellation=None):
        self._files = tuple(files)
        self._cancellation = cancellation
        self._refusal = None

    def as_manifest(self):
        return [{"path": path, "bytes": size, "sha256": digest,
                 "declared_paths": list(declared)}
                for path, size, digest, declared in self._files]

    @classmethod
    def from_manifest(cls, manifest):
        if type(manifest) is not list or len(manifest) > _MAX_INPUT_FILES:
            raise ValueError("invalid checkpoint input manifest")
        files, total, declarations = [], 0, 0
        for row in manifest:
            if type(row) is not dict or set(row) != {"path", "bytes", "sha256", "declared_paths"}:
                raise ValueError("invalid checkpoint input file identity")
            path, size, digest = row["path"], row["bytes"], row["sha256"]
            declared = row["declared_paths"]
            if (type(path) is not str or not path or "\0" in path or not Path(path).is_absolute()
                    or type(size) is not int or size < 0
                    or type(digest) is not str or len(digest) != 64
                    or any(char not in "0123456789abcdef" for char in digest)
                    or type(declared) is not list or not 1 <= len(declared) <= _MAX_INPUT_FILES):
                raise ValueError("invalid checkpoint input file identity")
            declarations += len(declared)
            if (declarations > _MAX_INPUT_FILES
                    or any(type(value) is not str or not value or "\0" in value
                           or not Path(value).is_absolute() for value in declared)
                    or declared != sorted(set(declared))):
                raise ValueError("invalid checkpoint input declaration paths")
            total += size
            files.append((path, size, digest, tuple(declared)))
        paths = [row[0] for row in files]
        if (paths != sorted(set(paths)) or total > _MAX_INPUT_BYTES
                or len(_json(manifest)) > _MAX_INPUT_METADATA_BYTES):
            raise ValueError("checkpoint input manifest exceeds its budget or repeats paths")
        return cls(files)

    def refuse(self, message):
        if self._refusal is None:
            self._refusal = "checkpoint input binding changed or became unavailable: " + str(message)[:4096]

    def verify(self):
        if self._refusal is not None:
            raise ValueError(self._refusal)
        remaining = _MAX_INPUT_BYTES
        for path, size, digest, declared in self._files:
            try:
                def check_resolution():
                    for value in declared:
                        original = Path(value)
                        if original.is_symlink() or str(original.resolve(strict=True)) != path:
                            raise ValueError("declared file path was redirected: " + value)

                check_resolution()
                actual = _regular_file(Path(path), max_bytes=remaining,
                                       cancellation=self._cancellation)
                check_resolution()
                if actual != {"bytes": size, "sha256": digest}:
                    raise ValueError(path)
                remaining -= actual["bytes"]
            except Exception as error:
                self.refuse(path + ": " + str(error))
                raise ValueError(self._refusal) from error


def _checkpoint_inputs(value, *, cancellation=None):
    """Freeze explicit local files before imports, constructors or observers."""
    from .cancellation import _check_cancelled

    _check_cancelled(cancellation)
    if value is None:
        return None
    if isinstance(value, _CheckpointInputs):
        if cancellation is not None:
            value._cancellation = cancellation
        value.verify()
        return value
    if isinstance(value, (str, bytes, os.PathLike)):
        raise TypeError("checkpoint_inputs must be an iterable of file paths")
    base = Path.cwd()
    entries = list(itertools.islice(iter(value), _MAX_INPUT_FILES + 1))
    if len(entries) > _MAX_INPUT_FILES:
        raise ValueError("checkpoint inputs exceed their 4096-file budget")
    paths, path_bytes = {}, 0
    for entry in entries:
        _check_cancelled(cancellation)
        text = os.fspath(entry)
        if not isinstance(text, str) or not text or "\0" in text:
            raise ValueError("checkpoint input must be a nonempty text path without NUL")
        path = Path(text)
        if not path.is_absolute():
            path = base / path
        if path.is_symlink():
            raise ValueError("checkpoint input must be a regular file, not a symlink: " + str(path))
        declared = str(path)
        path = str(path.resolve(strict=True))
        if path not in paths or declared not in paths[path]:
            path_bytes += len(declared.encode("utf-8"))
            if path not in paths:
                path_bytes += len(path.encode("utf-8"))
            if path_bytes > _MAX_INPUT_METADATA_BYTES:
                raise ValueError("checkpoint input paths exceed their 1 MiB metadata budget")
            paths.setdefault(path, set()).add(declared)
    files, remaining = [], _MAX_INPUT_BYTES
    for path in sorted(paths):
        record = _regular_file(Path(path), max_bytes=remaining, cancellation=cancellation)
        remaining -= record["bytes"]
        files.append((path, record["bytes"], record["sha256"], tuple(sorted(paths[path]))))
    result = _CheckpointInputs(files, cancellation=cancellation)
    if len(_json(result.as_manifest())) > _MAX_INPUT_METADATA_BYTES:
        raise ValueError("checkpoint input paths exceed their 1 MiB metadata budget")
    result.verify()
    return result


def _read_document(path: Path):
    with _open_regular(path) as stream:
        before = os.fstat(stream.fileno())
        if before.st_size > _MAX_BYTES:
            raise ValueError("checkpoint exceeds its byte budget")
        raw = stream.read(_MAX_BYTES + 1)
        after = os.fstat(stream.fileno())
    if len(raw) > _MAX_BYTES:
        raise ValueError("checkpoint exceeds its byte budget")
    # ubs:ignore -- equality compares public filesystem stat tuples, never secret credentials.
    if _signature(before) != _signature(after) or _path_signature(after) != _path_signature(path.lstat()) or len(raw) != after.st_size:
        raise ValueError("checkpoint changed while reading")
    return json.loads(raw)


def _scan_error(error):
    # os.walk otherwise silently skips unreadable directories. An incomplete
    # inventory cannot be evidence that a completed render remains intact.
    raise error


def _publication_inventory(destination: Path, format: str, size, digest, frame_count=None):
    """Verify the native receipt and return the journal's per-file inventory."""
    mismatch = f"checkpoint artifact is missing or modified: native receipt mismatch at {destination}"
    if type(size) is not int or size < 0:
        raise ValueError(mismatch)
    if format != "png_sequence":
        files = _inventory(destination)
        if (len(files) != 1 or files[0]["path"] != ""
                or files[0]["bytes"] != size or files[0]["sha256"] != digest):
            raise ValueError(mismatch)
        return files

    if type(frame_count) is not int or not 0 < frame_count < _MAX_FILES:
        raise ValueError("checkpoint PNG sequence has an invalid frame count or exceeds its file budget")
    before = destination.lstat()
    if not stat.S_ISDIR(before.st_mode):
        raise ValueError(f"checkpoint PNG sequence must be a directory: {destination}")
    names = [f"frame_{index:06d}.png" for index in range(frame_count)]
    expected = set(names)
    expected.add("FMN_COMPLETE")
    with os.scandir(destination) as entries:
        for entry in entries:
            if entry.name not in expected or not entry.is_file(follow_symlinks=False):
                raise ValueError(mismatch)
            expected.remove(entry.name)
    if expected:
        raise ValueError(mismatch)

    marker = _regular_file(destination / "FMN_COMPLETE")
    marker_bytes = b"fmn-atomic-directory-v1\n"
    if marker != {"bytes": len(marker_bytes), "sha256": hashlib.sha256(marker_bytes).hexdigest()}:
        raise ValueError(mismatch)
    files = [{"path": "FMN_COMPLETE", **marker}]
    # PngSink hashes the length-prefixed leaf name and raw encoded bytes in
    # sequence order, followed by the count. The completion marker is separate.
    tree = hashlib.sha256(b"fmn-png-sequence-tree/v1\0")
    total = 0
    for name in names:
        leaf = name.encode("ascii")
        tree.update(len(leaf).to_bytes(8, "little"))
        tree.update(leaf)
        frame = _regular_file(destination / name, sequence_hash=tree)
        total += frame["bytes"]
        files.append({"path": name, **frame})
    tree.update(frame_count.to_bytes(8, "little"))
    if (total != size or tree.hexdigest() != digest
            or _signature(before) != _signature(destination.lstat())):
        raise ValueError(mismatch)
    return files


def _inventory(destination: Path) -> list[dict[str, Any]]:
    if destination.is_symlink():
        raise ValueError(f"checkpoint artifact cannot be a symlink: {destination}")
    if not destination.is_dir():
        return [{"path": "", **_regular_file(destination)}]
    files = []
    for directory, dirs, names in os.walk(destination, followlinks=False, onerror=_scan_error):
        for name in dirs:
            if (Path(directory) / name).is_symlink():
                raise ValueError("checkpoint sequences cannot contain symlinks")
        for name in names:
            path = Path(directory) / name
            files.append({"path": path.relative_to(destination).as_posix(), **_regular_file(path)})
            if len(files) > _MAX_FILES:
                raise ValueError("checkpoint artifact inventory exceeds its file budget")
    if not files:
        raise ValueError(f"checkpoint artifact directory is empty: {destination}")
    return sorted(files, key=lambda item: item["path"])


class _CheckpointFile:
    """An exclusive, process-scoped journal owner. Lock files intentionally persist.

    Kernel locks release on process exit, including crashes, so resume does not
    need stale-lock deletion. Artifact publication remains exclusively native.
    """

    schema = _SCHEMA
    version = _VERSION

    def __init__(self, path: os.PathLike[str] | str, *, resume: bool, key: str, inputs=None):
        text = os.fspath(path)
        if not isinstance(text, str) or not text or "\0" in text:
            raise ValueError("checkpoint must be a nonempty text path without NUL")
        if not isinstance(key, str) or not key or len(key.encode("utf-8")) > 4096:
            raise ValueError("checkpoint requires a nonempty resume_key of at most 4096 UTF-8 bytes")
        # Freeze cwd without resolving the leaf: a symlink must be refused,
        # not turned into permission to overwrite its target.
        original = Path(text).absolute()
        self.path = original.parent.resolve() / original.name
        self.lock_path = self.path.with_name(self.path.name + ".lock")
        self.resume, self.key = resume, key
        self.document = None
        self.lock = None
        self.plan = None
        self.artifacts: dict[str, Any] = {}
        self.completed: dict[str, dict[str, Any]] = {}
        self.inputs = inputs

    def verify_inputs(self):
        if self.inputs is not None:
            self.inputs.verify()

    def _bind_inputs(self, plan):
        if self.inputs is not None:
            plan["checkpoint_inputs"] = self.inputs.as_manifest()
        return plan

    def __enter__(self):
        self.verify_inputs()
        self.path.parent.mkdir(parents=True, exist_ok=True)
        flags = os.O_RDWR | os.O_CREAT | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_BINARY", 0)
        if self.lock_path.is_symlink():
            raise ValueError("checkpoint lock cannot be a symlink")
        descriptor = os.open(self.lock_path, flags, 0o600)
        try:
            if not stat.S_ISREG(os.fstat(descriptor).st_mode):
                raise ValueError("checkpoint lock must be a regular file")
            self.lock = os.fdopen(descriptor, "r+b")
        except BaseException:
            os.close(descriptor)
            raise
        try:
            if os.name == "nt":
                import msvcrt
                if os.fstat(self.lock.fileno()).st_size == 0:
                    self.lock.write(b"\0")
                    self.lock.flush()
                self.lock.seek(0)
                msvcrt.locking(self.lock.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl
                fcntl.flock(self.lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            if self.path.is_symlink():
                raise ValueError("checkpoint cannot be a symlink")
            if self.resume:
                document = _read_document(self.path)
                if (not isinstance(document, dict) or document.get("schema") != self.schema
                        or type(document.get("version")) is not int or document["version"] != self.version):
                    raise ValueError("unsupported batch checkpoint schema/version")
                if document.get("key") != self.key:
                    raise ValueError("checkpoint resume_key does not match")
                self.document = document
            elif os.path.lexists(self.path):
                raise FileExistsError(f"checkpoint already exists; use resume=True: {self.path}")
            return self
        except BaseException:
            self.__exit__(None, None, None)
            raise

    def __exit__(self, *_):
        if self.lock is not None:
            # Closing releases both flock and Windows byte-range locks.
            self.lock.close()
            self.lock = None

    def validate_destinations(self, destinations):
        for destination in destinations:
            for own_path in (self.path, self.lock_path):
                if (own_path == destination or destination in own_path.parents
                        or own_path in destination.parents):
                    raise ValueError("checkpoint and its lock must be outside published artifacts")

    def _publish(self, payload):
        if self.lock is None:
            raise RuntimeError("checkpoint must be opened before publication")
        if len(payload) > _MAX_BYTES:
            raise ValueError("checkpoint exceeds its byte budget")
        descriptor, temporary = tempfile.mkstemp(prefix=self.path.name + ".", suffix=".tmp", dir=self.path.parent)
        try:
            with os.fdopen(descriptor, "wb") as stream:
                stream.write(payload)
                stream.flush()
                os.fsync(stream.fileno())
            self.verify_inputs()
            os.replace(temporary, self.path)
            if os.name != "nt":
                descriptor = os.open(self.path.parent, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0))
                try:
                    os.fsync(descriptor)
                finally:
                    os.close(descriptor)
        finally:
            if os.path.exists(temporary):
                os.unlink(temporary)


class BatchCheckpoint(_CheckpointFile):
    """Per-scene plans over the shared locked, atomic checkpoint file owner."""

    @property
    def existing_destinations(self) -> set[Path]:
        if self.document is None:
            return set()
        try:
            destinations = {Path(row["destination"]) for row in self.document["outcomes"]
                            if row["status"] == "succeeded"}
            options = self.document.get("plan", {}).get("options", {})
            if options.get("subdivide") is True:
                from .subdivision_checkpoint import collection_destinations
                destinations.update(member for path in tuple(destinations)
                                    for member in collection_destinations(path, options))
            elif options.get("save_last_frame") is True:
                from .paired_checkpoint import paired_destinations
                destinations.update(paired_destinations(path, options["format"])[1]
                                    for path in tuple(destinations))
            # This only permits preflight to proceed. prepare() must still
            # match the whole plan and verify every member before execution.
            return destinations
        except (KeyError, TypeError) as error:
            raise ValueError("invalid checkpoint outcomes") from error

    def prepare(self, jobs, destinations, options):
        # resume_key is an explicit caller assertion about source/assets. Keep
        # constructor parameters JSON-only when checkpointing so changes are
        # rejected rather than silently reusing another invocation's outputs.
        plan = {"constructor_inputs": "json-values-v1",
                "jobs": [{"name": job.name, "destination": str(path),
                          "scene": _scene_identity(job.scene),
                          "scene_kwargs": _constructor_values(dict(job.scene_kwargs or {}))}
                         for job, path in zip(jobs, destinations)], "options": options}
        self._prepare_plan(plan, [job.name for job in jobs], destinations, options)

    def prepare_sources(self, names, destinations, options, *, source,
                        source_digest, working_directory, variants=None):
        """Bind data-only worker identities without importing a Scene class.

        Entry-source bytes and invocation cwd are part of this plan, unlike a
        sequential live-class plan. Helpers/assets still require the caller's
        resume_key. Worker count, timeout and failure policy are scheduling
        choices: they may change when retrying unfinished jobs.
        """
        if not 1 <= len(names) == len(destinations) <= 65536:
            raise ValueError("checkpoint source jobs must match their destinations")
        if (not isinstance(source_digest, str) or len(source_digest) != 64
                or any(char not in "0123456789abcdef" for char in source_digest)):
            raise ValueError("checkpoint source requires its SHA-256 digest")
        plan = {"constructor_inputs": "source-file-v1",
                "source": {"path": str(source), "sha256": source_digest,
                           "working_directory": str(working_directory)},
                "jobs": [{"name": name, "destination": str(path),
                          "scene": {"qualname": name}, "scene_kwargs": {}}
                         for name, path in zip(names, destinations)],
                "options": options}
        if variants is not None:
            if not isinstance(variants, list) or len(variants) != len(names):
                raise ValueError("checkpoint variants must match their source jobs")
            plan["constructor_inputs"] = "source-variants-v1"
            for row, variant in zip(plan["jobs"], variants):
                if (not isinstance(variant, dict) or set(variant) != {"scene", "scene_kwargs"}
                        or type(variant["scene"]) is not str or not variant["scene"].isidentifier()
                        or type(variant["scene_kwargs"]) is not dict):
                    raise ValueError("invalid checkpoint source variant")
                row["scene"] = {"qualname": variant["scene"]}
                row["scene_kwargs"] = _constructor_values(variant["scene_kwargs"])
        self._prepare_plan(plan, names, destinations, options)

    def _prepare_plan(self, plan, names, destinations, options):
        # Both entry points share the same receipt and artifact verifier.
        self.verify_inputs()
        self.plan = json.loads(_json(self._bind_inputs(plan)))
        if self.document is None:
            return
        # Python container equality conflates True, 1 and 1.0 (and +/-0.0).
        # Their constructor behavior can differ, even with an unchanged key.
        # Canonical JSON retains those distinctions but ignores mapping order.
        if _json(self.document.get("plan")) != _json(self.plan):
            raise ValueError("checkpoint scene plan or render options do not match")
        rows = self.document.get("outcomes")
        if not isinstance(rows, list) or len(rows) != len(names):
            raise ValueError("checkpoint outcomes do not match the scene plan")
        artifacts = self.document.get("artifacts")
        if not isinstance(artifacts, dict):
            raise ValueError("invalid checkpoint artifact inventory")
        for name, destination, row in zip(names, destinations, rows):
            if not isinstance(row, dict) or row.get("name") != name or row.get("destination") != str(destination):
                raise ValueError("checkpoint outcome identity does not match the scene plan")
            status = row.get("status")
            if status not in {"succeeded", "failed", "cancelled", "not_run"}:
                raise ValueError("invalid checkpoint outcome status")
            if status == "succeeded":
                receipt = row.get("result")
                if options.get("subdivide") is True:
                    from .subdivision_checkpoint import collection_inventory
                    actual = collection_inventory(receipt, destination, options)
                    if _json(artifacts.get(name)) != _json(actual):
                        raise ValueError(f"checkpoint clip collection is missing or modified: {destination}")
                    self.artifacts[name] = actual
                    self.completed[name] = row
                    continue
                if options.get("save_last_frame") is True:
                    from .paired_checkpoint import pair_inventory
                    actual = pair_inventory(receipt, destination, options)
                    if _json(artifacts.get(name)) != _json(actual):
                        raise ValueError(f"checkpoint output pair is missing or modified: {destination}")
                    self.artifacts[name] = actual
                    self.completed[name] = row
                    continue
                if options["format"] == "fmtl":
                    from .bundle_checkpoint import restore_bundle_receipt
                    bundle = restore_bundle_receipt(receipt, destination=destination, options=options)
                    size, digest = bundle.bytes, bundle.digest
                else:
                    if not isinstance(receipt, dict) or receipt.get("destination") != str(destination) or receipt.get("format") != options["format"] or receipt.get("certified") is not False:
                        raise ValueError("invalid checkpoint publication receipt")
                    size, digest = receipt.get("bytes"), receipt.get("digest")
                actual = _publication_inventory(destination, options["format"], size, digest,
                                                receipt.get("frame_count"))
                if _json(artifacts.get(name)) != _json(actual):
                    raise ValueError(f"checkpoint artifact is missing or modified: {destination}")
                self.artifacts[name] = actual
                self.completed[name] = row

    def constructor_kwargs(self, index: int) -> dict[str, Any]:
        """Return an isolated invocation of the already admitted constructor."""
        if self.plan is None:
            raise RuntimeError("checkpoint must be prepared before retrieving inputs")
        return json.loads(_json(self.plan["jobs"][index]["scene_kwargs"]))

    def record(self, outcomes):
        if self.lock is None or self.plan is None:
            raise RuntimeError("checkpoint must be opened and prepared before recording")
        rows = [outcome.as_dict() for outcome in outcomes]
        for outcome in outcomes:
            if outcome.status == "succeeded" and outcome.name not in self.artifacts:
                receipt = outcome.result
                if self.plan["options"].get("subdivide") is True:
                    from .subdivision_checkpoint import collection_inventory
                    self.artifacts[outcome.name] = collection_inventory(
                        receipt.as_dict(), outcome.destination, self.plan["options"])
                    continue
                if self.plan["options"].get("save_last_frame") is True:
                    from .paired_checkpoint import pair_inventory
                    self.artifacts[outcome.name] = pair_inventory(
                        receipt.as_dict(), outcome.destination, self.plan["options"])
                    continue
                bundle_mode = self.plan["options"]["format"] == "fmtl"
                if bundle_mode:
                    from .bundle_checkpoint import restore_bundle_receipt
                    receipt = restore_bundle_receipt(receipt.as_dict(), destination=outcome.destination,
                                                     options=self.plan["options"])
                self.artifacts[outcome.name] = _publication_inventory(
                    outcome.destination, self.plan["options"]["format"], receipt.bytes, receipt.digest,
                    receipt.frame_count if self.plan["options"]["format"] == "png_sequence" else None)
        payload = _json({"schema": _SCHEMA, "version": _VERSION, "key": self.key,
                         "plan": self.plan, "outcomes": rows, "artifacts": self.artifacts})
        self._publish(payload)
