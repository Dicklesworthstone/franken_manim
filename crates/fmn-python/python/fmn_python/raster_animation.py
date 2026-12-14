"""Image/material transitions on the shared Animation and native texture paths.

The host freezes input conversions once. Native resources own all color,
resampling and publication; Choreo owns timing, compositions and frame capture.
"""
from __future__ import annotations

from bisect import bisect_right
from functools import wraps
import importlib
from itertools import accumulate
import math
import operator

from .image_authoring import _editing, _encoded_source, _source, _pixels
from .movement import _install_lifecycle

_METADATA = ("image_path", "image_file", "dark_image_file", "texture_file", "num_textures")


def __getattr__(name):
    if name == "RasterTransition":
        return importlib.import_module("manimlib")._RasterAnimation
    if name == "GifPlayback":
        return importlib.import_module("manimlib")._GifPlayback
    raise AttributeError(name)


def install_raster_animation(native):
    g = vars(native)
    if g.get("_FMN_RASTER_ANIMATION_INSTALLED", False):
        return
    if not callable(g.get("_RasterTransition")):
        raise ImportError("native raster transition kernel is missing")
    Animation = g["Animation"]
    Image, Textured = g["ImageMobject"], g["TexturedSurface"]
    NativePlan = g["_RasterTransition"]

    class GifPlayback(Animation):
        """Play an animated GIF on the scene clock, optionally on an existing image.

        Bytes or a path are decoded once at construction. Each frame keeps its
        encoded delay; a zero delay occupies one centisecond. Finite GIF loop
        counts are honored. An indefinitely looping GIF plays once unless the
        caller selects a finite number of cycles. run_time rescales the clip.
        """
        def __init__(self, source, *, image=None, height=None, cycles=None, **kwargs):
            if image is not None and not isinstance(image, Image):
                raise TypeError("GifPlayback image must be an ImageMobject")
            if image is not None and height is not None:
                raise ValueError("height only applies when GifPlayback constructs an image")
            if cycles is not None:
                if isinstance(cycles, bool):
                    raise TypeError("GIF cycles must be an integer")
                cycles = operator.index(cycles)
                if not 1 <= cycles <= 65536:
                    raise ValueError("GIF cycles must be in [1, 65536]")
            encoded, self._gif_path = _encoded_source(g, source)
            self.repeat_count, frames = g["_decode_gif_animation"](encoded, source_path=self._gif_path)
            self.frame_delays = tuple(delay for delay, _ in frames)
            self._gif_frames = tuple(frame for _, frame in frames)
            self._gif_ends = tuple(accumulate(max(1, delay) for delay in self.frame_delays))
            self.cycles = (self.repeat_count or 0) + 1 if cycles is None else cycles
            if image is None:
                image = Image(self._gif_frames[0], height=4.0 if height is None else height)
                image.image_path = self._gif_path
            if kwargs.get("run_time_frames") is None and "run_time" not in kwargs:
                ticks = self._gif_ends[-1] * self.cycles
                seconds = ticks / 100.0
                # Choreo schedules the exact ceiling of binary seconds. An
                # upward-rounded decimal duration must not add a capture.
                numerator, denominator = seconds.as_integer_ratio()
                if numerator * 100 > ticks * denominator:
                    seconds = math.nextafter(seconds, 0.0)
                kwargs["run_time"] = seconds
            kwargs.setdefault("rate_func", g["_linear_rate"])
            super().__init__(image, **kwargs)

        def interpolate_mobject(self, alpha):
            value = float(self.get_sub_alpha(self.time_spanned_alpha(alpha), 0, 1))
            if not math.isfinite(value):
                raise ValueError("GIF playback rate function must return a finite alpha")
            period = self._gif_ends[-1]
            if value >= 1:
                index = len(self._gif_frames) - 1
            else:
                total = period * self.cycles
                value = max(0.0, value)
                # Compare in alpha space so an authored boundary such as 0.58
                # selects the new frame even when 0.58 * 100 rounds below 58.
                nearest = round(value * total)
                tick = nearest if value >= nearest / total else nearest - 1
                index = bisect_right(self._gif_ends, tick % period)
            if index != self._gif_index:
                self.mobject.set_image(self._gif_frames[index])
                self.mobject.image_path = self._gif_path
                self._gif_index = index

    def prepare_gif(animation):
        animation._gif_index = None

    GifPlayback.__module__ = __name__
    GifPlayback.__qualname__ = "GifPlayback"
    _install_lifecycle(g, GifPlayback, prepare_gif)
    g["_GifPlayback"] = GifPlayback

    class RasterTransition(Animation):
        """Crossfade one native image or material, without changing its geometry.

        Image inputs use the ordinary array/encoded-image/path boundary and are
        frozen at construction. The starting material is captured at begin(),
        including for just-in-time Succession members. Color interpolation is
        premultiplied linear light; final endpoints keep their original bytes.
        """
        def __init__(self, mobject, image, dark_image=None, *, ffmpeg_bin=None, **kwargs):
            if not isinstance(mobject, (Image, Textured)):
                raise TypeError("RasterTransition requires an ImageMobject or textured surface/mesh")
            if isinstance(mobject, Image) and dark_image is not None:
                raise ValueError("image quads do not accept a dark-side texture")
            kwargs.setdefault("suspend_mobject_updating", True)
            super().__init__(mobject, **kwargs)
            self._raster_plan = None
            with _editing(mobject):
                self._raster_end, path = _source(g, image, ffmpeg_bin)
                dark, dark_path = (None, None) if dark_image is None else _source(g, dark_image, ffmpeg_bin)
                if path is not None and dark_path is not None:
                    if g["_pathlib"].Path(path).resolve() == g["_pathlib"].Path(dark_path).resolve():
                        dark = None
                self._raster_dark = dark
                self._raster_destination = dict(image_path=path)
                if isinstance(mobject, Textured):
                    self._raster_destination.update(image_file=path, dark_image_file=dark_path,
                                                    num_textures=1 if dark is None else 2)
                    if isinstance(mobject, g["TexturedGeometry"]):
                        self._raster_destination["texture_file"] = path

        def interpolate_mobject(self, alpha):
            if self._raster_plan is None:
                raise RuntimeError("RasterTransition must begin before interpolation")
            # One material, not one interpolation per geometry-family member.
            # Use the same time-span/rate normalization as the base Animation.
            value = float(self.get_sub_alpha(self.time_spanned_alpha(alpha), 0, 1))
            if not math.isfinite(value):
                raise ValueError("raster transition rate function must return a finite alpha")
            self._raster_plan.apply(self.mobject, value)
            attrs = vars(self.mobject)
            if value <= 0:
                for key in _METADATA:
                    if key not in self._raster_metadata:
                        attrs.pop(key, None)
                attrs.update(self._raster_metadata)
            elif value >= 1:
                attrs.update(self._raster_destination)
            else:
                attrs.update({key: None for key in _METADATA if key in attrs and key != "num_textures"})
                if isinstance(self.mobject, Textured):
                    attrs["num_textures"] = 2 if self._raster_plan.has_dark else 1

        def get_all_mobjects_to_update(self):
            # No live dependency geometry: both materials are frozen values.
            # Ordinary updaters of the real mobject still follow Scene's policy.
            return ()

    RasterTransition.__module__ = __name__
    RasterTransition.__qualname__ = "RasterTransition"

    def prepare(animation):
        with _editing(animation.mobject):
            plan = NativePlan(animation.mobject, animation._raster_end, animation._raster_dark)
            attrs = vars(animation.mobject)
            metadata = {key: attrs[key] for key in _METADATA if key in attrs}
            animation._raster_metadata = metadata
            animation._raster_plan = plan

    _install_lifecycle(g, RasterTransition, prepare)
    begin, finish, abort = RasterTransition.begin, RasterTransition.finish, RasterTransition.abort

    def release_failed_begin(self):
        try:
            return begin(self)
        except BaseException:
            self._raster_plan = None
            raise

    def release_finish(self):
        try:
            return finish(self)
        finally:
            self._raster_plan = None

    def release_abort(self):
        try:
            return abort(self)
        finally:
            self._raster_plan = None

    RasterTransition.begin = release_failed_begin
    RasterTransition.finish, RasterTransition.abort = release_finish, release_abort
    g["_RasterAnimation"] = RasterTransition

    def image_override(self, image, *, ffmpeg_bin=None):
        return RasterTransition(self, image, ffmpeg_bin=ffmpeg_bin)

    def pixels_override(self, pixels):
        with _editing(self):
            value = g["_RasterImage"](*_pixels(g["_np"], pixels))
        return RasterTransition(self, value)

    def textures_override(self, image, dark_image=None, *, ffmpeg_bin=None):
        return RasterTransition(self, image, dark_image, ffmpeg_bin=ffmpeg_bin)

    def texture_pixels_override(self, pixels, dark_pixels=None):
        with _editing(self):
            light = g["_RasterImage"](*_pixels(g["_np"], pixels))
            dark = None if dark_pixels is None else g["_RasterImage"](*_pixels(g["_np"], dark_pixels))
        return RasterTransition(self, light, dark)

    def apply_to_method_target(animation, target):
        # A single setter remains a geometry-independent RasterTransition.
        # Once an ordinary target method is chained, Transform owns both axes.
        # Reuse the prepared resource: never decode a file or sample an input
        # array again when promoting an already-constructed override.
        if getattr(animation, "_movement_active", False):
            raise RuntimeError("cannot chain an active raster animation")
        with _editing(target):
            g["_replace_raster_image"](target, animation._raster_end, animation._raster_dark)
            vars(target).update(animation._raster_destination)

    for override in (image_override, pixels_override, textures_override, texture_pixels_override):
        override._fmn_apply_to_target = apply_to_method_target
        override._fmn_method_animation_defaults = {"suspend_mobject_updating": True}

    Image.set_image._override_animate = image_override
    Image.set_pixel_array._override_animate = pixels_override
    Textured.set_textures._override_animate = textures_override
    Textured.set_pixel_array._override_animate = texture_pixels_override

    # The shared builder applies options without replaying initialization.
    # Guard our live native plan before that configuration can mutate it.
    Builder = g["_AnimationBuilder"]
    previous_build = Builder.build

    @wraps(previous_build)
    def build(self):
        result = self.overridden_animation
        if isinstance(result, RasterTransition) and getattr(result, "_movement_active", False):
            raise RuntimeError("cannot rebuild an active raster animation")
        return previous_build(self)

    Builder.build = build
    g["_FMN_RASTER_ANIMATION_INSTALLED"] = True
