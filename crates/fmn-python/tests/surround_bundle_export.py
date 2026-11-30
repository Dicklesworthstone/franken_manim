"""Real Python surround PCM reaches recorded/compact FMTL without speaker loss."""
from pathlib import Path
import tempfile
import manimlib as m
from fmn_python import SoundData, export_bundle


with tempfile.TemporaryDirectory() as directory:
    root = Path(directory)
    identities = {}
    for channels, mask in ((6, 0x003f), (6, 0x060f), (8, 0x063f)):
        samples = [0.0] * (channels * channels)
        for channel in range(channels):
            samples[channel * channels + channel] = (channel + 1) / 16
        source = SoundData(samples, sample_rate=8, channels=channels, channel_mask=mask)

        class Audible(m.Scene):
            default_file_writer_config = {"ffmpeg_bin": str(root / "absent decoder")}

            def construct(self):
                self.construct_calls = getattr(self, "construct_calls", 0) + 1
                self.add(m.Square(side_length=0.5, fill_opacity=1))
                self.add_sound(source)
                self.wait(0.25)

        for storage in ("recorded", "compact"):
            for camera in (False, True):
                expected = None
                for workers in (1, 4):
                    path = root / f"{mask}-{storage}-{camera}-{workers}.fmtl"
                    scene = Audible()
                    result = export_bundle(
                        scene, path, storage=storage, camera=camera,
                        audio=True, audio_sample_rate=8, audio_channels=channels,
                        audio_channel_mask=mask, audio_threads=workers,
                        fps=8, resolution=(32, 18))
                    assert scene.construct_calls == 1
                    assert result.soundtrack.channel_mask == mask
                    assert result.soundtrack.sample_frames == channels
                    assert result.as_dict()["fmtl_minor"] == 4
                    assert result.as_dict()["soundtrack"]["channel_mask"] == mask
                    if storage == "compact":
                        assert result.as_dict()["picture_fmtl_minor"] == 3
                    data = path.read_bytes()
                    rate, decoded_channels, pcm = _test_bundle_pcm(data)
                    assert (rate, decoded_channels, pcm) == (8, channels, samples)
                    assert _test_bundle_channel_mask(data) == mask
                    if expected is not None:
                        assert data == expected
                    expected = data
                identities[mask, storage, camera] = result.digest
    for storage in ("recorded", "compact"):
        for camera in (False, True):
            assert identities[0x003f, storage, camera] != identities[0x060f, storage, camera]

    class Unconstructed(m.Scene):
        def __init__(self):
            raise AssertionError("invalid speaker settings reached authored construction")

    for channels, mask in ((6, None), (6, 0), (6, 0x0037), (5, 0x003f), (6, True), (9, 0x063f)):
        destination = root / "invalid.fmtl"
        try:
            export_bundle(Unconstructed, destination, audio=True,
                          audio_channels=channels, audio_channel_mask=mask)
        except (ValueError, TypeError):
            pass
        else:
            raise AssertionError("invalid speaker layout was admitted")
        assert not destination.exists()

    pristine = m.Scene()
    for mask in (True, 0, 0x0037):
        try:
            m._portal_begin_soundtrack_bundle(
                pristine, str(root / "invalid-native.fmtl"), 32, 18, 8, 0,
                100, 65536, 65536, False, 8, 6, 1, 65536, False, channel_mask=mask)
        except (ValueError, TypeError):
            pass
        else:
            raise AssertionError("native bundle entry accepted an invalid speaker layout")
        assert "_fmn_owned_render_session" not in vars(pristine)
        assert not (root / "invalid-native.fmtl").exists()

    mono = SoundData([0.25, -0.5], sample_rate=8, channels=1)

    class Mono(m.Scene):
        def construct(self):
            self.add_sound(mono)
            self.wait(0.25)

    legacy = None
    for index, mask in enumerate((None, 0, 4)):
        result = export_bundle(Mono, root / f"mono-{index}.fmtl", audio=True,
                               audio_sample_rate=8, audio_channels=1,
                               audio_channel_mask=mask, fps=8, resolution=(32, 18))
        data = result.destination.read_bytes()
        if legacy is not None:
            assert data == legacy
        legacy = data
        assert result.soundtrack.channel_mask is None
        assert result.as_dict()["fmtl_minor"] == 2
        assert "channel_mask" not in result.as_dict()["soundtrack"]
