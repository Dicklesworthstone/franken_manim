"""FMTL admission for source-file workers; capture and receipts stay shared.

Only plain settings cross process boundaries. The native recorder, soundtrack
mixer, publication owner and checkpoint receipt schema are not reimplemented.
"""
from collections.abc import Mapping


def prepare_bundle_options(native, *, camera, audio, limits, audio_options,
                           resolution, fps, threads, animation_range, subdivide,
                           save_last_frame, reproducible, output_options,
                           storage="recorded", compact_limits=None):
    from .bundle_export import (
        _validated_audio_options, _validated_batch_storage, _validated_bundle_output_options,
        require_bundle_capability,
    )

    if type(camera) is not bool or type(audio) is not bool:
        raise TypeError("bundle_camera and bundle_audio must be bool")
    if (threads is not None or animation_range is not None or subdivide
            or save_last_frame or reproducible):
        raise native._CapabilityError(
            "FMTL process batches require complete scene capture without pixel-output "
            "options, threads, ranges, subdivision, paired output or source certification"
        )
    if ((resolution is not None and resolution[0] * resolution[1] > 16_777_216)
            or (fps is not None and fps > 240)):
        raise ValueError("bundle export requires at most 16M pixels and 1..240 FPS")
    if audio_options is not None and not isinstance(audio_options, Mapping):
        raise TypeError("bundle_audio_options must be a mapping or None")
    if audio_options is not None and not audio:
        raise ValueError("bundle_audio_options require bundle_audio=True")
    capture, storage_options = _validated_batch_storage(
        storage=storage, compact_limits=compact_limits, limits=limits)
    result = {"bundle_camera": camera, "bundle_limits": capture, **storage_options}
    if audio:
        rate, channels, workers, budget, decoder, mask = _validated_audio_options(
            audio=True, _native=native, **({} if audio_options is None else dict(audio_options)))
        result.update(bundle_audio=True, bundle_audio_options={
            "audio_sample_rate": rate, "audio_channels": channels,
            "audio_threads": workers, "max_audio_bytes": budget,
            **({"audio_channel_mask": mask} if mask is not None else {}),
            **({"audio_ffmpeg": True} if decoder else {}),
        })
    decoder = result.get("bundle_audio_options", {}).get("audio_ffmpeg", False)
    overrides = _validated_bundle_output_options(output_options, audio=audio, audio_ffmpeg=decoder)
    if overrides:
        result["_output_options"] = overrides
    require_bundle_capability(native, camera=camera, audio=audio, storage=storage,
                              audio_ffmpeg=decoder)
    return result
