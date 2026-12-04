# Host asset resolution for Python scenes

`fmn_python.asset_resolver` lets a host supply local files for URL asset names
without changing scene source. It is an explicit context manager; the portal
does not download anything or install a network client.

```python
from pathlib import Path
from manimlib import Scene, SVGMobject
from fmn_python import asset_resolver, render_scene

assets = {
    "https://example.invalid/diagram.svg": Path("assets/diagram.svg"),
}

class Example(Scene):
    def construct(self):
        self.add(SVGMobject("https://example.invalid/diagram.svg"))

with asset_resolver(assets.__getitem__):
    render_scene(Example, "frame.png", format="png")
```

The synchronous callback receives the complete URL, including its query and
fragment, and returns an existing regular filesystem path as a string or
`os.PathLike`. Relative paths are anchored to the current directory when the
callback returns. A missing mapping can raise `KeyError`; a host acquisition
failure can raise its own exception. Those errors retain their original type,
message and traceback. The engine does not retry or substitute another asset.

The same `find_file` route serves raster images, textured surfaces, SVGs, OBJ
models and sound cues. Ordinary local names still search the configured asset
directories and extensions, without calling the resolver. Native codecs,
decoder limits, and each consumer's path rules remain in force. Returning a
URL, a network/device path, a directory or a special file does not bypass those
boundaries. The resolver checks for a regular file before any consumer opens it.

The host owns acquisition policy and file lifetime. If it downloads a file,
it is responsible for transport limits and publication of that file before
returning. The portal does not copy, cache or delete the result. Keep it
available and unchanged through rendering and audio mixing; some consumers
read assets after their initial lookup.

## Scope and compatibility

Nested scopes restore the preceding resolver even when a callback or scene
raises. Registrations belong to the current Python execution context;
independent contexts and threads do not overwrite one another. Contexts
explicitly copied by the host retain normal `contextvars` behavior.

Spawned rendering workers do not inherit or serialize a parent's callback.
Register inside the source/worker execution where resolution is needed, or
provide ordinary local asset names to those workers. There is no implicit
process-wide or persistent registration.

With no resolver, URLs retain the named `AssetFetcher` capability refusal.
Using a resolver requires a matching native wheel. An older native module
without the certification-state query refuses resolution before calling the
host.

## Certified rendering

The comprehensive plan excludes a host `AssetFetcher` from certified captures.
Every URL dispatch checks both the real Python certification recorder and
native certified-output ownership before invoking the callback. The native
query also covers direct certified PNG/sequence and WAV acquisition, without
requiring a public `RenderSession` wrapper. A callback cannot return a file
into a certified capture it started itself: admission is checked again after
it returns.

Use existing local asset paths for certified rendering. The existing source,
asset and runtime closure checks continue to govern those paths. The resolver
does not expand the certified capability policy or label network acquisition
as a reproducible input.

## Verification

`crates/fmn-python/tests/test_asset_resolution.py` runs without the native
extension. It executes the production bootstrap's `find_file` body with only
the native query supplied by the harness; Python capture tests use real effect
recorders. It covers context isolation, nesting, malformed results, host
exceptions, recursion, local lookup, default refusal and both admission guards.

The existing native `asset_root.py` acceptance harness additionally checks
URL-resolved image pixels, SVG geometry, byte-identical local/URL PNG output,
and actual WAV mixing. It exercises direct certified PNG and WAV acquisition,
abort, owner drop, overlapping captures, finish failure and SVG refusal.
