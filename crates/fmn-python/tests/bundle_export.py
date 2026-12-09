"""Real native Python capture -> FMTL reader -> Lumen acceptance.

Executed by portal_studio::bundle::tests with two test-only native reader/
renderer functions. No native operation is mocked and no format is decoded in
Python. PNG comparison is on decoded RGBA, independent of compression level.
"""
from pathlib import Path
import hashlib
import tempfile

import manimlib as m
from fmn_python import BundleExportSession, export_bundle, render_scene


class UnhashableRate:
    __hash__ = None
    def __call__(self, alpha):
        return alpha * alpha


class Authored(m.Scene):
    def construct(self):
        self.calls = 0
        moving = m.Square(side_length=1, fill_opacity=1, stroke_width=0)
        moving.shift(2 * m.LEFT)
        follower = m.Square(side_length=0.4, fill_opacity=1, stroke_width=0)
        def follow(mob, dt):
            self.calls += 1
            mob.move_to(moving.get_center() + m.UP)
        follower.add_updater(follow)
        self.add(moving, follower)
        self.play(moving.animate.shift(3 * m.RIGHT), run_time=0.125,
                  rate_func=UnhashableRate())
        self.wait(0.125)
        self.play()  # no phantom segment
        self.wait(0)  # a real zero-frame segment


class LiveSymbolicValues(m.Scene):
    def construct(self):
        self.formula = m.Tex("z = a+b", color=m.RED).scale(3)
        self.readout = self.formula.make_value_changeable("a+b", 1 + 2j)
        self.add(self.formula)
        self.wait(1 / 8)
        self.play(m.ChangeDecimalToValue(self.readout, -2j),
                  run_time=1 / 2, rate_func=m.linear)
        self.wait(1 / 8)
        assert self.readout.get_value() == -2j
        assert self.formula.get_part_by_tex(r"\decimalmob")[0] is self.readout



with tempfile.TemporaryDirectory(prefix="fmn-python-fmtl-") as temporary:
    root = Path(temporary)
    for fps in (24, 30, 60):
        scene = Authored()
        destination = root / f"authored-{fps}.fmtl"
        receipt = export_bundle(scene, destination, resolution=(96, 54), fps=fps)
        data = destination.read_bytes()
        assert receipt.digest == hashlib.sha256(data).hexdigest()
        assert receipt.bytes == len(data)
        assert receipt.frame_count == 2 * ((fps + 7) // 8)
        assert receipt.segment_count == 3
        assert receipt.as_dict()["certified_source"] is False
        calls = scene.calls
        indices = list(range(receipt.frame_count))
        replay = _test_bundle_frames(data, indices, 96, 54, 1)
        assert replay == _test_bundle_frames(data, indices, 96, 54, 4)
        assert list(reversed(replay)) == _test_bundle_frames(data, list(reversed(indices)), 96, 54, 2)
        assert scene.calls == calls, "replay executed authored callbacks"
        assert replay[0] != replay[-1], "animation did not change its visible output"
        # Deterministic authoring and independent direct renderer execution.
        again = root / f"again-{fps}.fmtl"
        assert export_bundle(Authored, again, resolution=(96, 54), fps=fps).digest == receipt.digest
        direct = root / f"direct-{fps}"
        render_scene(Authored, direct, format="png_sequence", resolution=(96, 54), fps=fps, threads=1)
        assert replay == [_test_png_pixels(str(path)) for path in sorted(direct.glob("*.png"))]
        exact = export_bundle(Authored, root / f"exact-{fps}.fmtl", resolution=(96, 54), fps=fps,
                              max_output_bytes=len(data))
        assert exact.bytes == len(data)
        too_small = root / f"too-small-{fps}.fmtl"
        try:
            export_bundle(Authored, too_small, resolution=(96, 54), fps=fps,
                          max_output_bytes=len(data) - 1)
        except RuntimeError:
            pass
        else:
            raise AssertionError("output budget did not reject encoding")
        assert not too_small.exists()

        # Storage changes independently of Python callbacks, the frame clock,
        # render-only projection and the direct-render oracle above.
        compact_scene = Authored()
        compact_path = root / f"compact-{fps}.fmtl"
        compact = export_bundle(compact_scene, compact_path, storage="compact",
                                resolution=(96, 54), fps=fps)
        compact_data = compact_path.read_bytes()
        assert compact.as_dict()["fmtl_minor"] == 3
        assert compact.as_dict()["storage"] == "compact"
        assert (compact.frame_count, compact.segment_count) == (receipt.frame_count, receipt.segment_count)
        assert compact_scene.calls == calls
        assert _test_bundle_frames(compact_data, indices[::-1], 96, 54, 4) == replay[::-1]
        assert compact_scene.calls == calls, "compact replay executed authored callbacks"
        compact_again = root / f"compact-again-{fps}.fmtl"
        assert export_bundle(Authored, compact_again, storage="compact",
                             resolution=(96, 54), fps=fps).digest == compact.digest

    # A canonical-work refusal must not publish the successful prefix, even
    # though compact storage itself could have admitted its encoded bytes.
    exhausted = root / "compact-work-exhausted.fmtl"
    try:
        export_bundle(Authored, exhausted, storage="compact", fps=24,
                      compact_limits={"max_snapshot_work_bytes": 1})
    except RuntimeError as error:
        assert "snapshot work" in str(error)
    else:
        raise AssertionError("compact canonical work budget was ignored")
    assert not exhausted.exists()

    class Static(m.Scene):
        def construct(self):
            self.add(m.Square(fill_opacity=1))
    static = export_bundle(Static, root / "static.fmtl", resolution=(96, 54), fps=30)
    assert static.frame_count == static.segment_count == 1

    # Exact frame requests retain their authored empty timeline on every
    # portable recording route. A static scene with no duration request still
    # exports its terminal still.
    for storage in ("recorded", "compact"):
        for camera in (False, True):
            for audio in (False, True):
                for operation in ("wait", "play", "static"):
                    scene = m.Scene()
                    path = root / f"zero-{storage}-{camera}-{audio}-{operation}.fmtl"
                    with BundleExportSession(scene, path, resolution=(96, 54), fps=24,
                                             storage=storage, camera=camera, audio=audio) as session:
                        square = m.Square(fill_opacity=1, stroke_width=0)
                        scene.add(square)
                        if operation == "play":
                            scene.play(square.animate.shift(m.RIGHT), run_time_frames=0)
                        elif operation == "wait":
                            scene.wait_frames(0)
                    receipt = session.result
                    expected = 0 if operation in ("wait", "play") else 1
                    assert receipt.frame_count == expected, (storage, camera, audio, operation)
                    assert scene.get_frame_count() == 0, "terminal still advanced the scene clock"
                    assert receipt.soundtrack is None, "a no-cue export gained audio"
                    data = path.read_bytes()
                    assert receipt.bytes == len(data)
                    assert receipt.digest == hashlib.sha256(data).hexdigest()
                    assert _test_bundle_counts(data) == (expected, receipt.segment_count)
                    if not camera and expected == 0:
                        try:
                            _test_bundle_frames(data, [0], 96, 54, 1)
                        except (ValueError, RuntimeError):
                            pass
                        else:
                            raise AssertionError("empty bundle exposed a synthetic first frame")

    class Ends(m.Scene):
        def construct(self):
            self.add(m.Square())
            self.wait(0.125)
            raise m.EndScene()
    assert export_bundle(Ends, root / "end.fmtl", fps=24).frame_count == 3

    class Swallows(m.Scene):
        def construct(self):
            try:
                self.wait(0.25)
            except RuntimeError:
                pass
    path = root / "partial.fmtl"
    try:
        export_bundle(Swallows, path, max_frames=1, fps=24)
    except RuntimeError:
        pass
    else:
        raise AssertionError("swallowed capture failure published a partial bundle")
    assert not path.exists()

    for name, change in (("camera shift", lambda scene: scene.camera.frame.shift(m.RIGHT)),
                         ("depth", lambda scene: scene.add(m.Square().shift(m.OUT))),
                         ("audio", lambda scene: scene.add_sound("not-decoded-for-fmtl.wav"))):
        path = root / "unsupported.fmtl"
        try:
            with BundleExportSession(m.Scene(), path, resolution=(96, 54), fps=24) as session:
                change(session.scene)
        except (m._CapabilityError, RuntimeError):
            pass
        else:
            raise AssertionError(f"unrepresentable side channel was dropped: {name}")
        assert not path.exists()

    protected = root / "protected.fmtl"
    protected.write_bytes(b"existing user artifact")
    try:
        export_bundle(Static, protected)
    except FileExistsError:
        pass
    else:
        raise AssertionError("export clobbered an existing artifact")
    assert protected.read_bytes() == b"existing user artifact"

    # The final native atomic create, not only begin-time probing, is authoritative.
    raced = root / "raced.fmtl"
    try:
        with BundleExportSession(m.Scene(), raced) as session:
            session.scene.add(m.Square())
            raced.write_bytes(b"concurrent winner")
    except FileExistsError:
        pass
    else:
        raise AssertionError("publication race overwrote another writer")
    assert raced.read_bytes() == b"concurrent winner"


    # A symbolic slot starts as a complex readout directly, then crosses to an
    # imaginary value. Recording/replay must preserve the same native frames
    # as ordinary Python playback, including the first bound value.
    direct = root / "live-values-direct"
    render_scene(LiveSymbolicValues, direct, format="png_sequence",
                 resolution=(96, 54), fps=8, threads=1)
    expected = [_test_png_pixels(str(path)) for path in sorted(direct.glob("*.png"))]
    assert len(expected) == 6
    assert len(set(bytes(frame) for frame in expected[:5])) == 5
    for storage in ("recorded", "compact"):
        scene = LiveSymbolicValues()
        destination = root / f"live-values-{storage}.fmtl"
        receipt = export_bundle(scene, destination, storage=storage,
                                resolution=(96, 54), fps=8)
        data = destination.read_bytes()
        assert receipt.frame_count == 6 and receipt.segment_count == 3
        assert receipt.digest == hashlib.sha256(data).hexdigest()
        indices = list(range(receipt.frame_count))
        for threads in (1, 4):
            assert _test_bundle_frames(data, indices, 96, 54, threads) == expected
            assert _test_bundle_frames(data, indices[::-1], 96, 54, threads) == expected[::-1]
        assert scene.readout.get_value() == -2j, "replay mutated the authored live value"
