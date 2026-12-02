"""Resolve historical class configuration on authored animations."""

from functools import wraps
from inspect import Parameter, signature

from .legacy_config import declared_config


def install_legacy_animation_config(native):
    """Resolve authored CONFIG before Animation binds its timing and custom fields."""
    if getattr(native, "_FMN_ANIMATION_CONFIG_INSTALLED", False):
        return
    animation = native.Animation
    original = animation.__init__
    parameters = signature(original)
    named = {p.name for p in parameters.parameters.values()
             if p.name != "self" and p.kind != Parameter.VAR_KEYWORD}
    merge = native._FMN_ROOT.merge_dicts_recursively

    @wraps(original)
    def initialize(self, *args, **kwargs):
        if not hasattr(type(self), "CONFIG"):
            return original(self, *args, **kwargs)
        bound = parameters.bind(self, *args, **kwargs)
        supplied = {key: bound.arguments[key] for key in named if key in bound.arguments}
        extras = bound.arguments.get("kwargs", {})
        for key, value in declared_config(self, extras | supplied, merge).items():
            if key in named:
                bound.arguments[key] = value
            else:
                extras[key] = value
        bound.arguments["kwargs"] = extras
        return original(*bound.args, **bound.kwargs)

    animation.__init__ = initialize
    native._FMN_ANIMATION_CONFIG_INSTALLED = True
