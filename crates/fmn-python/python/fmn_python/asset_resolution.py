"""Explicit host URL resolution to existing files, without a network client.

The host owns acquisition and file lifetime. The portal keeps its normal
native decoders, path checks and resource limits. Certified captures admit
no host AssetFetcher, including captures acquired directly through native
methods rather than the public RenderSession wrapper.
"""
from __future__ import annotations

from contextlib import contextmanager
from contextvars import ContextVar
import errno
import os
from pathlib import Path
import re
import stat

from . import effect_audit


_resolver = ContextVar("fmn_asset_resolver", default=None)
_resolving = ContextVar("fmn_resolving_asset_urls", default=())
_SCHEME = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")


@contextmanager
def asset_resolver(resolver):
    """Resolve URL assets with a synchronous host ``resolver(url)`` callback.

    The callback must return an existing regular local file as a string or
    PathLike. It may acquire the file under the host's own network and storage
    policy; the portal does not download, copy, cache or remove it. Keep that
    file available until rendering or audio mixing has finished.

    Local filenames retain their ordinary lookup behavior. Nested scopes
    restore the preceding callback, and separate execution contexts/threads
    do not overwrite each other's callbacks. Spawned rendering workers need
    their own registration; callbacks are never serialized into jobs.

    Resolution requires a matching native wheel and is refused during any
    active certified capture, before the callback runs. An older wheel's
    missing certification query is a capability error, not permission to run.
    """
    if not callable(resolver):
        raise TypeError("asset_resolver requires a callable URL-to-local-path resolver")
    token = _resolver.set(resolver)
    try:
        yield
    finally:
        _resolver.reset(token)


def _check_standard(native_certification_active, error_type):
    if not callable(native_certification_active):
        raise error_type(
            "host AssetFetcher resolution requires a matching native wheel with "
            "the certification-state query"
        )
    if effect_audit.certification_active():
        raise error_type("certified rendering does not admit a host AssetFetcher")
    active = native_certification_active()
    if type(active) is not bool:
        raise error_type("native certification-state query did not return a bool")
    if active:
        raise error_type("certified rendering does not admit a host AssetFetcher")


def _local_file(value):
    # Match the existing raster path protocol: evaluate __fspath__ once and
    # retain authored exceptions. Do not canonicalize a symlink before the
    # ordinary consumer has applied its own path policy.
    path = os.fsdecode(os.fspath(value))
    if not path or "\0" in path:
        raise ValueError("asset resolver must return a nonempty local path without NUL")
    drive, _ = os.path.splitdrive(path)
    local_drive = len(drive) == 2 and drive[1] == ":"
    if path.startswith(("//", "\\\\")) or (_SCHEME.match(path) and not local_drive):
        raise ValueError("asset resolver must return a local file path, not a URL or network path")
    resolved = Path(os.path.abspath(path))
    mode = resolved.stat().st_mode
    if stat.S_ISDIR(mode):
        raise IsADirectoryError(errno.EISDIR, "asset resolver returned a directory", str(resolved))
    if not stat.S_ISREG(mode):
        raise ValueError("asset resolver must return an existing regular file")
    return resolved


def resolve_asset_url(url, *, native_certification_active=None, error_type=RuntimeError):
    """The existing find_file URL branch; never a replacement local lookup."""
    resolver = _resolver.get()
    if resolver is None:
        raise error_type(
            f"find_file cannot download {url!r}; network assets enter through the "
            "host-provided AssetFetcher; use fmn_python.asset_resolver to supply a local file"
        )
    _check_standard(native_certification_active, error_type)
    pending = _resolving.get()
    if url in pending:
        raise error_type(f"recursive host AssetFetcher resolution for {url!r}")
    token = _resolving.set((*pending, url))
    try:
        # Host exceptions retain their original type, message and traceback;
        # there is no hidden retry or fallback to another asset.
        value = resolver(url)
        # A host callback may start a capture. Recheck before handing its file
        # to a consumer, even though no capture was active at callback entry.
        _check_standard(native_certification_active, error_type)
        path = _local_file(value)
        # __fspath__ is authored code too. It runs once above; no authored
        # path protocol remains after this final admission check.
        _check_standard(native_certification_active, error_type)
        return path
    finally:
        _resolving.reset(token)
