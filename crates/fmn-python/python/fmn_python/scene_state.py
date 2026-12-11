"""Scene snapshots over Proscenium checkpoints and live Python projections.

Native checkpoints own records, roots, time and RNG. This module retains the
Python identities and callbacks those bytes cannot encode, and the separate
camera pose. It does not serialize executable code or rewind closure state.
"""
from __future__ import annotations

import copy
from functools import wraps
import operator
from typing import Any

from fmn_python import scene_attributes


def _method(cls, name, function):
    function.__name__ = name
    function.__qualname__ = cls.__qualname__ + "." + name
    function.__module__ = cls.__module__
    setattr(cls, name, function)


def _freeze_value(np, value, memo=None):
    """Use the same bounded owned-data policy for attributes and uniforms."""
    return scene_attributes.freeze(value, np, memo)


def _same_value(np, left, right, seen=None):
    """Compare exact data/aliases, without ndarray object equality callbacks."""
    return scene_attributes.same(np, left, right)


def _projection(attributes, uniforms, identities=None):
    if identities is None:
        return attributes, uniforms
    return ({key: attributes[key] for key in identities},
            {key: uniforms[key] for key in identities})


def _same_mobject(np, left, right, resources_equal=None):
    """Compare complete ordered families, including point-free roots/aliasing."""
    pending, forward, backward = [(left, right)], {}, {}
    while pending:
        a, b = pending.pop()
        if id(a) in forward:
            if forward[id(a)] != id(b):
                return False
            continue
        if id(b) in backward or type(a) is not type(b):
            return False
        forward[id(a)], backward[id(b)] = id(b), id(a)
        if a.data.dtype != b.data.dtype or not np.array_equal(a.data, b.data):
            return False
        if resources_equal is not None and not resources_equal(a, b):
            return False
        if not _same_value(np, dict(a.uniforms), dict(b.uniforms)):
            return False
        if (len(a.updaters) != len(b.updaters)
                or any(x is not y for x, y in zip(a.updaters, b.updaters))):
            return False
        for name in ("locked_data_keys", "const_data_keys", "locked_uniform_keys"):
            if getattr(a, name, set()) != getattr(b, name, set()):
                return False
        children_a, children_b = tuple(a.submobjects), tuple(b.submobjects)
        if len(children_a) != len(children_b):
            return False
        pending.extend(zip(children_a, children_b))
    return True


def _family(roots):
    """Keep every original proxy alive, including removed/shared descendants."""
    seen, visiting, result = set(), set(), []
    stack = [(root, False) for root in reversed(roots)]
    while stack:
        member, leaving = stack.pop()
        marker = id(member)
        if leaving:
            visiting.remove(marker)
            continue
        if marker in visiting:
            raise ValueError("SceneState cannot capture a cyclic Mobject family")
        if marker in seen:
            continue
        seen.add(marker)
        visiting.add(marker)
        result.append(member)
        stack.append((member, True))
        stack.extend((child, False) for child in reversed(tuple(member.submobjects)))
    return result


def _camera_values(core):
    default = copy.copy(core)
    default.to_default_state()
    return (tuple(core.center()), tuple(core.shape()), tuple(core.orientation()),
            core.field_of_view(), core.euler_axes(), tuple(default.orientation()))


def _active_frame(scene):
    # A checkpoint must not construct the lazy capture camera. Once present,
    # its frame can differ from the historical Scene.frame alias.
    camera = vars(scene).get("_camera")
    return scene.frame if camera is None else camera.frame


def _restore_camera(core, values):
    center, shape, orientation, fovy, axes, default_orientation = values
    # The native checkpoint (or become for a partial snapshot) has already
    # restored the five actual point records. Adopt the saved f64 pose without
    # rescaling those f32 controls or changing the checkpoint's record epoch.
    # Keep the same native object held by renderers and animation tracks.
    core.set_orientation(default_orientation)
    core.make_orientation_default()
    core.set_euler_axes(axes)
    core._adopt_geometry(center, shape)
    core.set_field_of_view(fovy)
    core.set_orientation(orientation)


def install_scene_state(native: Any) -> None:
    """Complete the existing public SceneState class without changing aliases."""
    g = vars(native)
    if g.get("_FMN_SCENE_STATE_INSTALLED", False):
        return
    State, Scene, np = g["SceneState"], g["Scene"], g["_np"]
    original_restore = State.restore_scene

    def images_match(left, right):
        # Equal pixels can come from different decoder jobs. A reused mirror
        # must retain the current input origin, including partial checkpoints
        # whose restoration uses mirrors instead of native checkpoint bytes.
        return g["_raster_images_equal"](left, right, include_inputs=True)

    def initialize(self, scene, ignore=None):
        if not isinstance(scene, Scene):
            raise TypeError("SceneState scene must be a Scene")
        ignored = set() if ignore is None else {id(obj) for obj in ignore}
        all_roots = tuple(scene.mobjects)
        roots = tuple(root for root in all_roots if id(root) not in ignored)
        members = _family(roots)
        alias, frame = scene.frame, _active_frame(scene)
        self._scene_frame = None if id(alias) in ignored else alias
        attribute_members = list(members)
        for candidate in (alias, frame):
            if (id(candidate) not in ignored
                    and all(candidate is not member for member in attribute_members)):
                attribute_members.append(candidate)
        self._attribute_members = tuple(attribute_members)
        self._attributes, self._uniforms = scene_attributes.capture_projection(attribute_members, np)
        self._scene, self.time, self.num_plays = scene, scene.get_time(), int(scene.num_plays)
        self._root_topologies = {
            id(root): tuple((id(member), tuple(id(child) for child in member.submobjects))
                            for member in _family([root]))
            for root in roots
        }
        previous = scene.undo_stack[-1] if scene.undo_stack else None
        last = {} if previous is None else previous.mobjects_to_copies
        old_topologies = getattr(previous, "_root_topologies", {})
        self.mobjects_to_copies = {}
        for root in roots:
            prior = last.get(root)
            if (prior is not None
                    and self._root_topologies[id(root)] == old_topologies.get(id(root))
                    and attributes_match(self, previous, id(root))
                    and bool(prior.looks_identical(root))
                    and _same_mobject(np, root, prior, images_match)):
                saved = prior
            else:
                saved = root.copy()
                for member in _family([saved]):
                    # Ordinary Mobject.copy deliberately shallow-copies extras.
                    # A checkpoint mirror must not change with a live ndarray.
                    extras = getattr(member.uniforms, "_extras", None)
                    if extras is not None:
                        member.uniforms._extras = _freeze_value(np, extras)
                    for name in ("locked_data_keys", "const_data_keys", "locked_uniform_keys"):
                        setattr(member, name, set(getattr(member, name, ())))
            self.mobjects_to_copies[root] = saved
        # Native bytes cannot encode Python callback identities or arbitrary
        # extension uniforms. Freeze those without copying executable objects.
        self._python_projections = []
        for member in members:
            self._python_projections.append((
                member, tuple(member.submobjects), tuple(member.updaters),
                self._uniforms[id(member)],
                tuple(set(getattr(member, name, ())) for name in (
                    "locked_data_keys", "const_data_keys", "locked_uniform_keys",
                )),
            ))
        self._camera_snapshot = None if id(frame) in ignored else (
            frame, _camera_values(frame._core), tuple(frame.updaters),
        )
        self._camera_records = (None if id(frame) in ignored
                                else np.array(frame.data, copy=True))
        self._ignored_camera = frame if id(frame) in ignored else None
        # Copying a bound Mobject allocates native helper entries. Capture
        # AFTER those allocations. Ignoring a non-drawable camera does not
        # require discarding the native record/clock/RNG checkpoint, even
        # though the frame is a listed root (fm-6l2i). The restore reseats
        # every captured root, then unlists an ignored frame, as the
        # Reference's restore keeps only the saved mobjects.
        self._checkpoint_roots = all_roots
        self._checkpoint = (bytes(scene._checkpoint_bytes())
                            if all(id(root) not in ignored or root is frame
                                   for root in all_roots) else None)

    def attributes_match(self, other, root_id):
        ids = [row[0] for row in self._root_topologies[root_id]]
        other_values = getattr(other, "_attributes", {})
        other_uniforms = getattr(other, "_uniforms", {})
        return (all(key in other_values and key in other_uniforms for key in ids)
                and scene_attributes.same(np,
                    _projection(self._attributes, self._uniforms, ids),
                    _projection(other_values, other_uniforms, ids)))

    def camera_matches(self, other):
        if self._scene_frame is not other._scene_frame:
            return False
        a, b = self._camera_snapshot, other._camera_snapshot
        if a is None or b is None:
            return a is b
        return (a[0] is b[0] and _same_value(np, a[1], b[1])
                and _same_value(np, self._camera_records, other._camera_records)
                and len(a[2]) == len(b[2])
                and all(x is y for x, y in zip(a[2], b[2]))
                and scene_attributes.same(np,
                    (self._attributes[id(a[0])], self._uniforms[id(a[0])]),
                    (other._attributes[id(b[0])], other._uniforms[id(b[0])])))

    def mobjects_match(self, state):
        if not isinstance(state, State):
            raise TypeError("mobjects_match expects a SceneState")
        left, right = self.mobjects_to_copies, state.mobjects_to_copies
        # A plain dict equality loses root order, which controls compositing.
        return (len(left) == len(right)
                and self._root_topologies == state._root_topologies
                and all(a is b and _same_mobject(np, ac, bc, images_match)
                        for (a, ac), (b, bc) in zip(left.items(), right.items()))
                and scene_attributes.same(np,
                    _projection(self._attributes, self._uniforms),
                    _projection(state._attributes, state._uniforms))
                and camera_matches(self, state))

    def equals(self, state):
        if not isinstance(state, State):
            return NotImplemented
        return (self.time == state.time and self.num_plays == state.num_plays
                and self.mobjects_match(state))

    def n_changes(self, state):
        if not isinstance(state, State):
            raise TypeError("n_changes expects a SceneState")
        if self is state:
            live, live_uniforms = scene_attributes.capture_projection(self._attribute_members, np)
            count = sum(not _same_mobject(np, mob, saved, images_match)
                        or not scene_attributes.same(np,
                            _projection(self._attributes, self._uniforms,
                                        [key for key, _ in self._root_topologies[id(mob)]]),
                            _projection(live, live_uniforms,
                                        [key for key, _ in self._root_topologies[id(mob)]]))
                        for mob, saved in self.mobjects_to_copies.items())
            count += int(self._scene_frame is not None
                         and self._scene.frame is not self._scene_frame)
            if self._camera_snapshot is not None:
                frame, values, callbacks = self._camera_snapshot
                count += int(_active_frame(self._scene) is not frame
                             or not _same_value(np, values, _camera_values(frame._core))
                             or not _same_value(np, self._camera_records, frame.data)
                             or len(callbacks) != len(frame.updaters)
                             or any(a is not b for a, b in zip(callbacks, frame.updaters))
                             or not scene_attributes.same(np,
                                 (self._attributes[id(frame)], self._uniforms[id(frame)]),
                                 (live[id(frame)], live_uniforms[id(frame)])))
            return count or int(not scene_attributes.same(np,
                _projection(self._attributes, self._uniforms), _projection(live, live_uniforms)))
        other = state.mobjects_to_copies
        # Compare two captured states, not a source object edited afterward.
        count = sum(mob not in other
                    or self._root_topologies[id(mob)] != state._root_topologies.get(id(mob))
                    or not attributes_match(self, state, id(mob))
                    or not _same_mobject(np, saved, other[mob], images_match)
                    for mob, saved in self.mobjects_to_copies.items())
        count += int(not camera_matches(self, state))
        # Cross-root container aliasing can change while each root still has
        # equal values in isolation. It must still register as a state edit.
        return count or int(not scene_attributes.same(np,
            _projection(self._attributes, self._uniforms),
            _projection(state._attributes, state._uniforms)))

    @wraps(original_restore)
    def restore(self, scene):
        if not isinstance(scene, Scene):
            raise TypeError("restore_scene expects a Scene")
        if scene is not self._scene:
            error = g.get("_ForeignStageError", ValueError)
            raise error("SceneState belongs to another Scene; copy its mobjects instead")
        # Allocate and validate the complete Python projection first. A
        # refusal must not leave restored geometry with newer authored data.
        prepared, uniforms = scene_attributes.prepare_projection(
            self._attributes, self._uniforms, np, self._attribute_members)
        projections = [
            (member, list(children), list(updaters), tuple(set(values) for values in locks))
            for member, children, updaters, _extras, locks in self._python_projections
        ]
        partial_edges = []
        if self._checkpoint is None:
            for member, children, _updaters, _locks in projections:
                current = tuple(member.submobjects)
                if (len(current) != len(children)
                        or any(a is not b for a, b in zip(current, children))):
                    partial_edges.append((member, children))
        # The native document also contains the ignored frame's live records.
        # Preserve their current values across that restore, just as its
        # separate orientation/FOV and Python attributes remain untouched.
        ignored_camera = self._ignored_camera
        ignored_geometry = None
        if ignored_camera is not None and self._checkpoint is not None:
            ignored_geometry = (np.array(ignored_camera.data, copy=True),
                                ignored_camera._core.center(), ignored_camera._core.shape())
        # Ignored drawable overlays require become-based restoration. Reattach
        # the captured proxies first: become aligns existing child slots and
        # would otherwise restore records onto replacements while authored
        # attributes still refer to the original children. Commit through the
        # live lists so native and Python edges agree. Clear all changed edges
        # before rebuilding, since an edit may have reversed an ancestry edge.
        for member, _children in partial_edges:
            member.submobjects.clear()
        for member, children in partial_edges:
            member.submobjects[:] = children
        original_restore(self, scene)
        if ignored_geometry is not None:
            records, center, shape = ignored_geometry
            ignored_camera.data[:] = records
            ignored_camera._core._adopt_geometry(center, shape)
        for member, children, updaters, locks in projections:
            if self._checkpoint is not None:
                # Native restore already restored graph edges and records.
                # Refresh only Python edges, preserving restored view epochs.
                member.submobjects._replace_projection(children)
            # become matches only the root's Python updater list, and neither
            # restore path carries the Python lock sets in native records.
            member.updaters[:] = updaters
            for name, values in zip(("locked_data_keys", "const_data_keys", "locked_uniform_keys"), locks):
                setattr(member, name, values)
        if self._checkpoint is not None:
            # Arena rollback also rolls back handle allocation. A newer
            # helper copy may have occupied a restored descendant's handle;
            # root-only reseating would leave that helper in the native
            # proxy registry. Rebind the complete captured family only after
            # its Python child lists agree with the restored native graph.
            scene._reseat_engine_roots(*self.mobjects_to_copies, family=True)
            # Rehydrate native-only roots and refresh back-edges before a caller
            # reads a retained child reference without first reading mobjects.
            _ = scene.mobjects
        # These copies were fully prepared before original_restore mutated
        # records/time/RNG. One memo also preserves aliases to authored data
        # and between different members, including a non-root camera frame.
        for member in self._attribute_members:
            if uniforms[id(member)] is not None:
                member.uniforms._extras = uniforms[id(member)]
        scene_attributes.restore(self._attribute_members, prepared)
        camera = vars(scene).get("_camera")
        current_frame = None if camera is None else camera.frame
        if self._scene_frame is not None:
            # The public alias setter also updates an existing capture camera.
            # Restore that alias without losing the independently saved view,
            # or changing a view explicitly excluded from this checkpoint.
            scene.frame = self._scene_frame
        if self._camera_snapshot is not None:
            frame, values, updaters = self._camera_snapshot
            if camera is None and frame is not self._scene_frame:
                camera = scene.camera
            if camera is not None:
                camera.frame = frame
            # A replacement camera can still be detached, and partial states
            # can omit an unlisted frame from their become walk. Its records
            # then need explicit restoration. For a checkpoint-owned frame
            # the bytes already match: do not write or advance its revision.
            records = self._camera_records
            current = frame.data
            if current.shape != records.shape:
                frame.resize(len(records))
                current = frame.data
            if current.tobytes() != records.tobytes():
                current[:] = records
            _restore_camera(frame._core, values)
            frame.updaters[:] = updaters
        elif camera is not None:
            camera.frame = current_frame

    for name, function in {
        "__init__": initialize, "__eq__": equals, "mobjects_match": mobjects_match,
        "n_changes": n_changes, "restore_scene": restore,
    }.items():
        _method(State, name, function)
    State.__hash__ = None
    _install_history(Scene)
    g["_FMN_SCENE_STATE_INSTALLED"] = True


def _install_history(Scene):
    """Commit history transitions only after the existing restore hook returns."""
    def limit(self):
        value = self.max_num_saved_states
        if isinstance(value, bool):
            raise TypeError("max_num_saved_states must be a nonnegative integer")
        try:
            value = operator.index(value)
        except TypeError:
            raise TypeError("max_num_saved_states must be a nonnegative integer") from None
        if value < 0:
            raise ValueError("max_num_saved_states must be nonnegative")
        return value

    def trim(stack, maximum):
        if len(stack) > maximum:
            del stack[:len(stack) - maximum]

    def save_state(self):
        maximum = limit(self)
        if maximum == 0:
            self.undo_stack.clear()
            self.redo_stack.clear()
            return self
        state = self.get_state()
        self.redo_stack.clear()
        if self.undo_stack and state == self.undo_stack[-1]:
            trim(self.undo_stack, maximum)
            return self
        self.undo_stack.append(state)
        trim(self.undo_stack, maximum)
        return self

    def undo(self):
        if not self.undo_stack:
            return
        maximum = limit(self)
        target = self.undo_stack[-1]
        current = self.get_state()
        self.restore_state(target)
        self.undo_stack.pop()
        self.redo_stack.append(current)
        trim(self.redo_stack, maximum)

    def redo(self):
        if not self.redo_stack:
            return
        maximum = limit(self)
        target = self.redo_stack[-1]
        current = self.get_state()
        self.restore_state(target)
        self.redo_stack.pop()
        self.undo_stack.append(current)
        trim(self.undo_stack, maximum)

    for name, function in {"save_state": save_state, "undo": undo, "redo": redo}.items():
        _method(Scene, name, function)
