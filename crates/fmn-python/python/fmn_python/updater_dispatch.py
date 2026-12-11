"""Public child-update dispatch with one deferred native pass per invocation.

Python owns virtual calls and updater-list snapshots. Native updater slots are
run only after the host traversal returns, with no Stage borrow across Python.
Invocation state never enters an object's copied/pickled attribute dictionary.
Public scene updates share one host/native boundary across camera and roots.
The native scheduler uses that same boundary for Python callbacks and public
overrides; native-only scenes retain the existing native updater dispatch.
"""
from __future__ import annotations

from inspect import getattr_static
from threading import local
from types import GetSetDescriptorType, MemberDescriptorType, MethodType

_class_dict = type.__dict__["__dict__"].__get__
_class_mro = type.__dict__["__mro__"].__get__
_MISSING = object()
_OBJECT_GETATTRIBUTE = _class_dict(object)["__getattribute__"]


def _generic_getattr(cls):
    """Whether attribute lookup on cls is object's own: the first
    __getattribute__ in its MRO is object's and no class defines __getattr__.
    Then `getattr(obj, "__dict__")` is `object.__getattribute__(obj,
    "__dict__")`, the same C lookup, and no authored code can run in it.
    Class namespaces are read through type's own descriptors."""
    getattribute = _MISSING
    for base in _class_mro(cls):
        namespace = _class_dict(base)
        if "__getattr__" in namespace:
            return False
        if getattribute is _MISSING and "__getattribute__" in namespace:
            getattribute = namespace["__getattribute__"]
    return getattribute is _OBJECT_GETATTRIBUTE


def _static_is(obj, name, expected):
    """`getattr_static(obj, name, None) is expected`, exact, in one MRO walk.

    The ordinary case needs no full static lookup: every class in the MRO has
    metaclass `type`, the first class defining `name` defines `expected`, the
    class keeps the standard `__dict__` descriptor (inspect._shadowed_dict's
    test), and the instance's own __dict__ does not hold `name`. Anything else
    takes getattr_static itself. Class dictionaries are read through type's
    own descriptor, and the instance's through the standard slot, so no
    authored descriptor runs (fm-5wq.31).
    """
    found, plain, shadow_seen = _MISSING, True, False
    for base in type(obj).__mro__:
        if type(base) is not type:
            return getattr_static(obj, name, None) is expected
        namespace = _class_dict(base)
        if found is _MISSING and name in namespace:
            found = namespace[name]
        if not shadow_seen and "__dict__" in namespace:
            attr = namespace["__dict__"]
            if not (type(attr) is GetSetDescriptorType
                    and attr.__name__ == "__dict__" and attr.__objclass__ is base):
                shadow_seen = True
                plain = type(attr) is MemberDescriptorType
    if found is not expected:
        return getattr_static(obj, name, None) is expected
    if plain:
        try:
            own = object.__getattribute__(obj, "__dict__")
        except AttributeError:
            own = None
        if own is not None and dict.__contains__(own, name):
            return getattr_static(obj, name, None) is expected
    return True


def _stored_attribute(obj, name, memo):
    """Read ordinary instance storage without invoking any authored code.

    Descriptors and unusual dictionaries need the public path. Class answers
    are valid only within a scan that runs no callbacks, and class identity
    keys avoid an authored metaclass's hash or equality methods.
    """
    cls = type(obj)
    key = (id(cls), name)
    plain = memo.get(key, _MISSING)
    if plain is _MISSING:
        plain = True
        for base in _class_mro(cls):
            namespace = _class_dict(base)
            if name in namespace:
                plain = False
                break
            attr = namespace.get("__dict__", _MISSING)
            if attr is not _MISSING and not (
                    type(attr) is GetSetDescriptorType
                    and attr.__name__ == "__dict__" and attr.__objclass__ is base):
                plain = False
                break
        memo[key] = plain
    if not plain:
        return _MISSING
    try:
        own = object.__getattribute__(obj, "__dict__")
    except AttributeError:
        return _MISSING
    return dict.get(own, name, _MISSING) if type(own) is dict else _MISSING


def install_updater_dispatch(native):
    g = vars(native)
    if g.get("_FMN_UPDATER_DISPATCH_INSTALLED", False):
        return
    Mobject = g["Mobject"]
    state = local()
    native_update = getattr_static(Mobject, "_update_native_mobject")
    live_children = g.get("_LiveSubmobjects")

    def stored_sequence(value):
        # Bypass custom iteration/length hooks: inspection must not create
        # another authored traversal or mutate a pass before native execution.
        kind = type(value)
        if kind is list or kind is live_children:
            return list.__len__(value), list.__iter__(value)
        if kind is tuple:
            return tuple.__len__(value), tuple.__iter__(value)
        return None

    class NativePass:
        def __init__(self):
            self.entries = []
            self.authored = False
            self.roots = []
            self.families = []

    def python_family(self, dt, recurse):
        frame = getattr(state, "frame", None)
        # A direct call to this private host-only helper must not accidentally
        # run native slots. Its children still use their public update hooks.
        jobs, ancestors = (NativePass(), ()) if frame is None or frame[0] is not self else frame[1:]
        if self._is_updating_suspended():
            # A later callback may resume this branch. A recursive native
            # shortcut would then admit descendants whose host visit was
            # pruned; retain the same recorded entries as the public path.
            jobs.authored = True
            return
        state.frame = None
        try:
            host_visit(self, dt, recurse, jobs, ancestors)
        finally:
            state.frame = frame

    def host_visit(self, dt, recurse, jobs, ancestors):
        if recurse:
            children = list(self.submobjects)
            jobs.families.append((self, children))
            for child in children:
                delegate_update(child, dt, jobs, (self, ancestors))
        for updater in list(self.updaters):
            self._dispatch_updater(updater, dt)

    def delegate_update(member, dt, jobs, ancestors, *, root=False):
        previous = getattr(state, "delegate", None)
        state.delegate = (member, jobs, ancestors, root)
        try:
            # Only pass dt: authored overrides choose their own recurse value.
            callback = member.update
            if (type(callback) is not MethodType or callback.__func__ is not update
                    or not _static_is(member, "_update_native_mobject", native_update)):
                jobs.authored = True
            callback(dt)
        finally:
            state.delegate = previous

    def families_unchanged(jobs):
        memo = {}
        for member, snapshot in jobs.families:
            current = stored_sequence(_stored_attribute(member, "submobjects", memo))
            if current is None or current[0] != len(snapshot):
                return False
            if any(before is not after for before, after in zip(snapshot, current[1])):
                return False
        return True

    def finish_native(jobs, roots):
        if not jobs.authored and families_unchanged(jobs):
            # The unchanged case keeps one recursive native call per root.
            for member, elapsed, recurse in roots:
                member._update_native_mobject(elapsed, recurse)
            return
        # A plain add_updater callback can change topology without overriding
        # update(). Rewalking the live graph would skip removed children and
        # tick newly added ones in this same pass, violating C-38. Validate all
        # snapshots before executing any native slot; fallback must never
        # replay work after a partly consumed native pass.
        # Child-first, path-wise; no recursive re-tick at every ancestor.
        # Check suspension at execution time, including ancestors suspended by
        # a later host callback or an earlier native updater in this phase.
        for member, elapsed, parents in jobs.entries:
            cursor = (member, parents)
            while cursor and not cursor[0]._is_updating_suspended():
                cursor = cursor[1]
            if not cursor:
                member._update_native_mobject(elapsed, False)

    def native_slots(self):
        # A bound family is one Stage family. A detached one keeps each
        # member's native entry in its own nursery, so ask each member.
        if self._is_bound():
            return self._has_native_updaters_in_family()
        return any(member._has_native_updaters_in_family()
                   for member in g["_family_preorder"](self))

    def update(self, dt=0, recurse=True):
        dt, recurse = float(dt), bool(recurse)
        # Reference Mobject.update (mobject.py:826) returns before recursing
        # when its family has no updaters, so no descendant update runs: an
        # authored override in an updater-free family is not called. The
        # native slots engine-backed features install keep the walk that
        # runs them.
        if not self.has_updaters() and not native_slots(self):
            return self
        delegate = getattr(state, "delegate", None)
        joined = delegate is not None and delegate[0] is self
        jobs, ancestors = (delegate[1], delegate[2]) if joined else (NativePass(), ())
        previous = getattr(state, "frame", None)
        # A deliberate update() inside an updater is an independent invocation,
        # not an implicit child visit, even when it updates this same object.
        state.delegate = None
        state.frame = (self, jobs, ancestors)
        try:
            self._update_python_family(dt, recurse)
            state.frame = None
            jobs.entries.append((self, dt, ancestors))
            if joined and delegate[3]:
                jobs.roots.append((self, dt, recurse))
            if not joined:
                finish_native(jobs, [(self, dt, recurse)])
        finally:
            state.frame = previous
            state.delegate = delegate
            if not joined:
                jobs.entries.clear()
                jobs.roots.clear()
                jobs.families.clear()
        return self

    for name, function in (("update", update), ("_update_python_family", python_family)):
        function.__name__ = name
        function.__qualname__ = Mobject.__qualname__ + "." + name
        function.__module__ = Mobject.__module__
        setattr(Mobject, name, function)
    Scene = g["Scene"]

    def update_mobjects(self, dt):
        dt = float(dt)
        # Reference scene.py:265 updates the scene list in order. The camera
        # frame is a member of that list (first, by its z_index) while it is
        # listed; once clear() or remove() drops it, its updaters stop
        # (fm-6l2i). Snapshot the roots before any callback runs, as the
        # native scene release path does.
        roots = list(self.mobjects)
        jobs = NativePass()
        try:
            for root in roots:
                delegate_update(root, dt, jobs, (), root=True)
            finish_native(jobs, jobs.roots)
        finally:
            # A later root's failure must not leak an earlier root's deferred
            # native callbacks into another update or retain the scene graph.
            jobs.entries.clear()
            jobs.roots.clear()
            jobs.families.clear()

    def should_update_mobjects(self):
        if self.always_update_mobjects:
            return True
        # has_updaters owns the recursive/live family query. Looking only at
        # each root's list misses callbacks on descendants. A listed camera
        # frame is one of the roots (fm-6l2i).
        return any(root.has_updaters() for root in self.mobjects)

    for name, function in (("update_mobjects", update_mobjects),
                           ("should_update_mobjects", should_update_mobjects)):
        function.__name__ = name
        function.__qualname__ = Scene.__qualname__ + "." + name
        function.__module__ = Scene.__module__
        setattr(Scene, name, function)

    # fm-j6lm: an authored Scene.update_frame override runs on every native frame, at the
    # scene-updater step. The Reference's update_frame advances time, updates mobjects and
    # captures; here the rational clock has already advanced this frame and capture follows
    # natively, so the base does only the mobject pass. Until the override reaches the base,
    # self.time and add_sound read the time before this frame's advance, as in the Reference,
    # where code before super().update_frame sees the previous time (colliding_blocks
    # timestamps its clack flashes and sounds there).
    base_update_frame = Scene.update_frame
    base_add_sound = Scene.add_sound
    core_time = getattr_static(g["_SceneCore"], "time")

    def pending_frame(self):
        return object.__getattribute__(self, "__dict__").get("_fmn_frame_pending")

    def update_frame(self, dt=0, force_draw=False):
        own = object.__getattribute__(self, "__dict__")
        if "_fmn_frame_pending" in own:
            del own["_fmn_frame_pending"]
            self.update_mobjects(float(dt))
            return None
        return base_update_frame(self, dt, force_draw)

    def scene_time(self):
        value = core_time.__get__(self, type(self))
        pending = pending_frame(self)
        return value if pending is None else value - pending

    def assign_time(self, value):
        core_time.__set__(self, value)

    def add_sound(self, sound_file, time_offset=0, gain=None, gain_to_background=None):
        pending = pending_frame(self)
        if pending is not None:
            time_offset = time_offset - pending
        return base_add_sound(self, sound_file, time_offset, gain, gain_to_background)

    for name, function in (("update_frame", update_frame), ("add_sound", add_sound)):
        function.__name__ = name
        function.__qualname__ = Scene.__qualname__ + "." + name
        function.__module__ = Scene.__module__
        function.__doc__ = getattr(getattr(Scene, name), "__doc__", None)
        setattr(Scene, name, function)
    Scene.time = property(scene_time, assign_time, doc=core_time.__doc__)
    from .movement import (_changed, _class_implementation, _implementation,
                           _plain_instance_dict, _protocols, _scan_implementation)

    object_hooks = ("update", "_update_python_family", "_update_native_mobject",
                    "_is_updating_suspended", "__getattribute__", "__getattr__")
    scene_hooks = ("update_mobjects", "__getattribute__", "__getattr__")
    object_protocols = scene_protocols = child_descriptors = scene_descriptors = None
    hook_names = ()
    child_protocols = {}
    _instance_dict = object.__getattribute__
    public_update_scan = g["_public_update_scan"]

    frame_baselines = {}

    def finalize():
        nonlocal object_protocols, scene_protocols, child_descriptors, scene_descriptors
        nonlocal hook_names
        frame_baselines.clear()
        object_protocols = _protocols(g, Mobject, object_hooks)
        # The names movement._changed looks for in an object's own __dict__.
        hook_names = tuple({name for baseline in object_protocols.values() for name in baseline})
        scene_protocols = _protocols(g, Scene, scene_hooks)
        child_descriptors = {cls: _implementation(cls, "submobjects")
                             for cls in object_protocols}
        scene_descriptors = {cls: {name: _implementation(cls, name)
                                  for name in ("frame", "mobjects")}
                             for cls in scene_protocols}
        frame_baselines.update({cls: _implementation(cls, "update_frame") for cls in scene_protocols})
        child_protocols.clear()
        for cls in (list, tuple, g.get("_LiveSubmobjects")):
            if cls is not None:
                child_protocols[cls] = {name: _implementation(cls, name)
                                        for name in ("__iter__", "__len__")}

    def frame_overridden(self, memo=None):
        # Admission never runs authored code: compare the class's implementation, without
        # calling a getter, with the portal's own for the nearest portal class in its MRO.
        cls = type(self)
        if "update_frame" in object.__getattribute__(self, "__dict__"):
            return True
        expected = next(frame_baselines[base] for base in cls.__mro__ if base in frame_baselines)
        return _class_implementation(cls, "update_frame", memo) is not expected

    def requires_public_update(self, pending=()):
        # Admission must not execute an authored getter, family walker, or
        # updater. Compare identities before reading ordinary shipping state.
        # Nothing authored runs during this scan, so no class can change in it:
        # per-class lookups are resolved once per scan (fm-5wq.31), not once
        # per family member per frame.
        memo = {}
        if _changed(self, scene_protocols, memo) or frame_overridden(self, memo):
            return True
        expected = next(scene_descriptors[cls] for cls in type(self).__mro__
                        if cls in scene_descriptors)
        if any(_class_implementation(type(self), name, memo) is not method
               for name, method in expected.items()):
            return True
        # An object's answer is its class's unless its own __dict__ holds a
        # name the lookup reads (movement._changed, _scan_implementation).
        # Decide each class once, from an object without such an entry, and
        # take the exact per-object path only for objects that have one: the
        # per-member helper calls cost ~9 us, and this runs every frame over
        # every member (PrimePanning: 2,400 members, a third of its time).
        # _public_update_scan runs that loop natively, calling these
        # decisions where the Python loop did and caching them per class for
        # this scan (fm-5wq.31: the loop itself cost ~3 us per member).

        storage, class_changes = {}, {}

        def member_changed(member):
            # Ordinary callbacks can edit topology without overriding update.
            # They need the same host/native snapshot boundary, including on
            # zero-dt lifecycle passes. Inspect only plain stored lists; an
            # opaque property/container needs the public path without running
            # its getter, iterator, or truth conversion during admission.
            updaters = _stored_attribute(member, "updaters", storage)
            if type(updaters) is list:
                if list.__len__(updaters):
                    return True
            elif type(updaters) is tuple:
                if tuple.__len__(updaters):
                    return True
            else:
                return True
            # The augmented instance hook below asks this helper about every
            # stored updater list. Keep class protocol comparisons cached;
            # only actual instance method overrides need the per-object test.
            own = object.__getattribute__(member, "__dict__")
            if not dict.keys(own).isdisjoint(hook_names):
                return _changed(member, object_protocols, memo)
            key = id(type(member))
            if key not in class_changes:
                class_changes[key] = _changed(member, object_protocols, memo)
            return class_changes[key]

        def submobjects_kept(cls):
            expected = next(child_descriptors[base] for base in cls.__mro__
                            if base in child_descriptors)
            return _class_implementation(cls, "submobjects", memo) is expected

        def container_changed(children, methods):
            return any(_scan_implementation(children, name, memo) is not method
                       for name, method in methods.items())

        # Adding the stored list name makes the existing native walk inspect
        # it per instance, rather than caching the first member's callback
        # presence for its class. No second Python graph traversal is needed.
        return public_update_scan(
            [*self.mobjects, *pending],
            (Mobject, (*hook_names, "updaters"), child_protocols, _instance_dict,
             _plain_instance_dict, member_changed, submobjects_kept,
             container_changed, _generic_getattr))

    def dispatch_public_update(self, dt):
        # A true result means BOTH host and native slots have completed. The
        # caller must then capture without a second native scene-updater pass.
        if frame_overridden(self):
            own = object.__getattribute__(self, "__dict__")
            own["_fmn_frame_pending"] = float(dt)
            try:
                self.update_frame(float(dt))
            finally:
                own.pop("_fmn_frame_pending", None)
            return True
        if not requires_public_update(self):
            return False
        self.update_mobjects(float(dt))
        return True

    for name, function in (("_fmn_requires_public_scene_update", requires_public_update),
                           ("_fmn_dispatch_public_scene_update", dispatch_public_update)):
        function.__name__ = name
        function.__qualname__ = Scene.__qualname__ + "." + name
        function.__module__ = Scene.__module__
        setattr(Scene, name, function)
    finalize()
    g["_fmn_finalize_updater_dispatch"] = finalize
    g["_FMN_UPDATER_DISPATCH_INSTALLED"] = True
