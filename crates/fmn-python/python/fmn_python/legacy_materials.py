"""Historical scalar controls for the native three-channel material."""

from .surface_admission import _finite


LIGHTING_CHANNELS = ("reflectiveness", "gloss", "shadow")


def lighting_overrides(reflectiveness, gloss, shadow):
    return {name: _finite(value, name, record=True)
            for name, value in zip(LIGHTING_CHANNELS, (reflectiveness, gloss, shadow))
            if value is not None}
