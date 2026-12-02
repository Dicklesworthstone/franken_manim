"""Vintage CONFIG dictionaries at native mobject initialization boundaries."""
from functools import wraps
import inspect

from .legacy_config import declared_config


def install_legacy_mobject_config(native):
    g = vars(native)
    if g.get("_FMN_MOBJECT_CONFIG_INSTALLED", False):
        return
    configuring = set()
    merge = g["_FMN_ROOT"].merge_dicts_recursively
    core_fields = tuple(g["_MOBJECT_INIT_PARAMETERS"])

    def install(owner, *forwarded):
        original = owner.__init__
        parameters = tuple(inspect.signature(original).parameters.values())[1:]
        positional = tuple(p.name for p in parameters if p.kind in (
            p.POSITIONAL_ONLY, p.POSITIONAL_OR_KEYWORD))
        accepted = {p.name for p in parameters if p.kind in (
            p.POSITIONAL_OR_KEYWORD, p.KEYWORD_ONLY)}
        accepted.update(forwarded)
        is_surface = owner is g["Surface"]
        if owner is g["Mobject"]:
            positional = core_fields

        @wraps(original)
        def initialize(self, *args, **kwargs):
            if not hasattr(type(self), "CONFIG") or id(self) in configuring:
                return original(self, *args, **kwargs)
            if is_surface and self._is_bound():
                # Surface owns this refusal before any authored state changes.
                return original(self, *args, **kwargs)
            # The first owning native constructor resolves the legacy fields.
            # Cooperative calls farther up the MRO use its normalized values.
            supplied = dict(zip(positional, args))
            resolved = declared_config(self, kwargs | supplied, merge)
            if args:
                merged = tuple(resolved.get(key, value) for key, value in zip(positional, args))
                args = merged + args[len(positional):]
            configuring.add(id(self))
            try:
                for key, value in resolved.items():
                    if key in accepted:
                        if key not in supplied:
                            kwargs[key] = value
                    else:
                        kwargs.pop(key, None)
                        setattr(self, key, value)
                return original(self, *args, **kwargs)
            finally:
                configuring.discard(id(self))
        owner.__init__ = initialize

    install(g["Mobject"], *core_fields)
    install(g["VMobject"], *core_fields)
    install(g["Surface"], *core_fields)
    g["_FMN_MOBJECT_CONFIG_INSTALLED"] = True
