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
        is_svg = owner is g["SVGMobject"]
        requires_detached = is_svg or issubclass(owner, g["Surface"])
        if owner is g["Mobject"]:
            positional = core_fields

        @wraps(original)
        def initialize(self, *args, **kwargs):
            if not hasattr(type(self), "CONFIG") or id(self) in configuring:
                return original(self, *args, **kwargs)
            if requires_detached and self._is_bound():
                # The constructor owns this refusal before authored state changes.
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
                        if is_svg and key in ("file_name", "height", "width"):
                            setattr(self, key, value)
                        if key not in supplied:
                            kwargs[key] = value
                    else:
                        kwargs.pop(key, None)
                        setattr(self, key, value)
                return original(self, *args, **kwargs)
            finally:
                configuring.discard(id(self))
        owner.__init__ = initialize
        return accepted

    install(g["Mobject"], *core_fields)
    vector_fields = install(g["VMobject"], *core_fields)
    install(g["SVGMobject"], *g["_NATIVE_VMOBJECT_STYLE_KEYS"], "shading",
            "reflectiveness", "gloss", "shadow")
    # Consume chart settings before Axes creates its NumberLines and before
    # NumberPlane budgets and constructs the grid from the resolved ranges.
    component_bounds = tuple(axis + "_" + part for axis in ("x", "y")
                             for part in ("min", "max", "step"))
    axes_fields = install(g["Axes"], *vector_fields, *component_bounds,
                          "center_point", "num_sampled_graph_points_per_tick")
    install(g["NumberPlane"], *axes_fields)
    install(g["ThreeDAxes"], *axes_fields, "z_min", "z_max", "z_step")
    surface_fields = install(g["Surface"], *core_fields)
    # Each solid supplies its own defaults before entering Surface. Resolve
    # an authored radius, resolution or material before those defaults bind.
    for name in ("ParametricSurface", "Disk3D", "Square3D", "Sphere", "Torus"):
        install(g[name], *surface_fields)
    cylinder_fields = install(g["Cylinder"], *surface_fields)
    install(g["Cone"], *cylinder_fields)
    # Line3D derives its axis, height and radius from its endpoints and width.
    install(g["Line3D"], *(cylinder_fields - {"axis", "height", "radius"}))
    # The cube face factory runs before the point-free Surface root exists.
    cube_fields = install(g["Cube"], "depth_test", "z_index")
    install(g["Prism"], *cube_fields)
    g["_FMN_MOBJECT_CONFIG_INSTALLED"] = True
