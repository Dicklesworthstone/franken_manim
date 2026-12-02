"""Resolve parameters declared by historical Manim subclasses."""

from copy import deepcopy


def declared_config(instance, kwargs, merge):
    """Resolve only declared keys. The caller owns attribute installation."""
    cls = type(instance)
    if not hasattr(cls, "CONFIG"):
        return {}
    layers = [vars(base)["CONFIG"] for base in reversed(cls.__mro__) if "CONFIG" in vars(base)]
    if not all(isinstance(layer, dict) for layer in layers):
        raise TypeError("Manim CONFIG declarations must be dictionaries")
    # Defaults belong to this instance. A caller-supplied mobject, callback,
    # or tracker is already an authored object and keeps its identity.
    defaults = deepcopy(merge(*layers))
    prepared = {key: vars(instance)[key] for key in defaults if key in vars(instance)}
    supplied = {key: kwargs[key] for key in defaults if key in kwargs}
    return merge(defaults, prepared, supplied)
