"""Owned palette lookup and sampling for the Python authoring surface."""
from functools import lru_cache
from itertools import islice
from operator import index

import numpy as np


_MAX_STOPS = 4096
_MAX_SAMPLES = 1_048_576


def _samples(values):
    values = np.asarray(values)
    if values.size > _MAX_SAMPLES:
        raise ValueError("color map exceeds the 1048576-sample budget")
    if values.dtype.kind not in "biuf" or not np.isfinite(values).all():
        raise ValueError("color map positions must be finite real numbers")
    return values


def _rgba(rgb):
    result = np.empty((*rgb.shape[:-1], 4))
    result[..., :3] = rgb
    result[..., 3] = 1.
    return result


def _between_stops(stops, positions):
    left = positions.astype(np.intp)
    right = np.minimum(left + 1, len(stops) - 1)
    fraction = (positions - left)[..., None]
    return (1. - fraction) * stops[left] + fraction * stops[right]


def gradient_map(colors, color_to_rgb):
    """Freeze the stops once, then interpolate over the same RGB segments as Atlas fields."""
    if isinstance(colors, (str, bytes)):
        raise TypeError("a color map needs an iterable of colors")
    colors = list(islice(colors, _MAX_STOPS + 1))
    if not 1 <= len(colors) <= _MAX_STOPS:
        raise ValueError("a color map needs 1..4096 color stops")
    stops = np.array([color_to_rgb(color) for color in colors], dtype=float)
    if (stops.shape != (len(colors), 3) or not np.isfinite(stops).all()
            or np.any(stops < 0) or np.any(stops > 1)):
        raise ValueError("color map stops must be finite RGB triples in [0, 1]")

    def sample(values):
        positions = np.clip(_samples(values).astype(float), 0., 1.) * (len(stops) - 1)
        return _rgba(_between_stops(stops, positions))

    return sample


@lru_cache(maxsize=8)
def _listed_stops(name):
    from ._colormap_tables import TABLES

    base = name.removesuffix("_r")
    if base not in TABLES:
        raise NotImplementedError(
            f"non-bundled matplotlib map {name!r}; available maps: 3b1b_colormap, "
            "viridis, plasma, inferno and magma"
        )
    stops = np.asarray(TABLES[base], dtype=float)
    stops.setflags(write=False)
    return stops if name == base else stops[::-1]


def listed_map(name):
    """Listed maps index a published table; integer positions are direct indices."""
    if not isinstance(name, str):
        raise TypeError("color map name must be a string")
    stops = _listed_stops(name)

    def sample(values):
        values = _samples(values)
        if values.dtype.kind == "f":
            values = np.clip(values.astype(float), 0., 1.) * len(stops)
        indices = np.clip(values, 0, len(stops) - 1).astype(np.intp)
        return _rgba(stops[indices])

    return sample


def color_list(name, count, default_stops, color_to_rgb):
    count = index(count)
    if not 0 <= count <= _MAX_SAMPLES:
        raise ValueError("number of colors must be in 0..1048576")
    if not isinstance(name, str):
        raise TypeError("color map name must be a string")
    stops = (np.asarray([color_to_rgb(color) for color in default_stops])
             if name == "3b1b_colormap" else _listed_stops(name))
    # The Reference resamples the RGB table continuously for this utility.
    return _between_stops(stops, np.linspace(0., len(stops) - 1, count))
