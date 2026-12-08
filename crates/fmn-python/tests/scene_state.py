"""Installed-wheel scene snapshots through native records, cameras and output.

No storage doubles are used here. Run via scripts/check_portal_runtime.sh in
an environment containing a wheel built from the same checkout.
"""
from __future__ import annotations

import copy
from pathlib import Path
import tempfile

import numpy as np
import manimlib as m
from fmn_python import render_scene
from manimlib.scene.scene import SceneState as QualifiedState


def close(actual, expected):
    np.testing.assert_allclose(actual, expected, atol=2e-5, rtol=1e-6)


def captured_families_styles_and_arrays():
    assert QualifiedState is m.SceneState
    scene = m.Scene()
    child = m.Square(fill_opacity=1, fill_color=m.WHITE)
    group = m.Group(child)
    group.uniforms["scene_gain"] = np.array([1., 2.])
    scene.add(group)
    state = scene.get_state()
    scene.undo_stack.append(state)
    mirror = state.mobjects_to_copies[group]
    saved_points = mirror[0].get_points().copy()
    assert len(group.data) == 0
    child.shift(m.RIGHT).set_fill(m.RED, opacity=.5)
    group.uniforms["scene_gain"][:] = 9
    changed = scene.get_state()
    assert not state.mobjects_match(changed)
    assert state.n_changes(changed) == 1
    assert changed.mobjects_to_copies[group] is not mirror
    np.testing.assert_array_equal(mirror[0].get_points(), saved_points)
    np.testing.assert_array_equal(mirror.uniforms["scene_gain"], [1., 2.])
    # Comparing two captures must not depend on later changes to their sources.
    before = state.n_changes(changed)
    child.shift(100 * m.UP)
    assert state.n_changes(changed) == before


def shared_child_identity():
    scene, shared = m.Scene(), m.Square()
    left, right = m.Group(shared), m.Group(shared)
    root = m.Group(left, right)
    scene.add(root)
    state = scene.get_state()
    replacement = m.Circle()
    left.set_submobjects([replacement])
    right.set_submobjects([])
    shared.shift(3 * m.RIGHT)
    state.restore_scene(scene)
    assert root[0] is left and root[1] is right
    assert left[0] is shared and right[0] is shared
    assert left in shared.parents and right in shared.parents
    assert left not in replacement.parents
    close(shared.get_center(), m.ORIGIN)


def updater_restoration():
    scene, square, events = m.Scene(), m.Square(), []
    def original(obj, dt):
        events.append((obj, dt))
    square.add_updater(original, call=False)
    square.uniforms["state_array"] = np.array([2., 4.])
    scene.add(square)
    state = scene.get_state()
    square.updaters[:] = [lambda obj: events.append("wrong updater")]
    square.uniforms["state_array"][:] = 99
    state.restore_scene(scene)
    assert len(square.updaters) == 1 and square.updaters[0] is original
    scene.update(0.)
    assert events and all(isinstance(event, tuple) and event[0] is square for event in events)
    np.testing.assert_array_equal(square.uniforms["state_array"], [2., 4.])
    square.uniforms["state_array"][:] = 7
    state.restore_scene(scene)
    np.testing.assert_array_equal(square.uniforms["state_array"], [2., 4.])


def constructor_z_index_sets_the_root_and_orders_scene_add():
    # Mobject.__init__ takes z_index (mobject.py:89) and sets it on the root
    # only; Scene.add sorts roots by it. Values measured in the pinned
    # Reference (fm-constructor-z-index-4mq7).
    square, circle = m.Square(z_index=2), m.Circle(z_index=-1)
    dot = m.Dot()
    group = m.VGroup(dot, z_index=1)
    assert (square.z_index, circle.z_index, group.z_index, dot.z_index) == (2, -1, 1, 0)
    assert [mob.z_index for mob in m.Text("ab", z_index=3).get_family()] == [3, 0, 0]
    scene = m.Scene()
    scene.add(square, circle, group)
    assert [type(mob).__name__ for mob in scene.mobjects] == [
        "CameraFrame", "Circle", "VGroup", "Square"]


def ordered_roots():
    scene = m.Scene()
    left, right = m.Square(), m.Circle()
    scene.add(left, right)
    state = scene.get_state()
    scene.clear()
    scene.add(right, left)
    assert not state.mobjects_match(scene.get_state())
    state.restore_scene(scene)
    # clear() dropped the frame; the state restores it first (fm-6l2i).
    assert len(scene.mobjects) == 3
    assert scene.mobjects[0] is scene.frame
    assert scene.mobjects[1] is left and scene.mobjects[2] is right


def scene_mobjects_follow_every_structural_change():
    # fm-5wq.31: Scene.mobjects reuses its projection of the native roots
    # while the Stage topology and the proxy registry are unchanged. Every
    # read below follows a change the projection must see.
    import gc

    def roots(scene):
        return [id(mob) for mob in scene.mobjects]

    scene = m.Scene()
    frame = id(scene.frame)  # the list starts with the frame (fm-6l2i)
    a, b, c = m.Square(), m.Circle(), m.Dot()
    group = m.Group(a)
    scene.add(group, b)
    assert roots(scene) == [frame, id(group), id(b)] == roots(scene)
    assert all(x is y for x, y in zip(scene.mobjects, scene.mobjects))
    scene.remove(b)
    assert roots(scene) == [frame, id(group)]
    scene.add(c)
    assert roots(scene) == [frame, id(group), id(c)]
    scene.bring_to_back(c)
    assert roots(scene) == [id(c), frame, id(group)]
    group.add(b)
    assert roots(scene) == [id(c), frame, id(group)]
    assert [id(x) for x in group.submobjects] == [id(a), id(b)]
    group.set_submobjects([b, a])
    assert [id(x) for x in scene.mobjects[2].submobjects] == [id(b), id(a)]
    group.remove(b)
    assert [id(x) for x in scene.mobjects[2].submobjects] == [id(a)]
    # Removing a rooted member ungroups its ancestor in place.
    scene.remove(a)
    assert roots(scene) == [id(c), frame]
    # A root whose proxy may die with its last Python reference: the next
    # read must still project it, then reuse whatever proxy it projected.
    scene.add(m.Square())
    gc.collect()
    shells = scene.mobjects
    # add() re-sorts by z_index, which returns the frame (-1) ahead of c.
    assert len(shells) == 3 and shells[0] is scene.frame and shells[1] is c
    assert isinstance(shells[2], m.Mobject)
    kept = shells[2]
    del shells
    gc.collect()
    assert scene.mobjects[2] is kept


def native_only_edits_reach_python_through_scene_mobjects():
    # fm-5wq.31: after an edge change, Scene.mobjects re-verifies only the
    # lists whose native child epoch moved. A native-only edit (as Choreo
    # makes, here through the binding's own commit primitive, so the live
    # list is not told) must still reach the Python list and back-edges.
    scene = m.Scene()
    a, b, c = m.Square(), m.Circle(), m.Dot()
    group = m.VGroup(a, b)
    scene.add(group, c)
    scene.mobjects
    group._replace_submobjects([b, c])
    assert [id(x) for x in group.submobjects] == [id(a), id(b)]  # not yet told
    scene.mobjects
    assert [id(x) for x in group.submobjects] == [id(b), id(c)]
    assert group not in a.parents and group in c.parents


def projection_rereads_only_moved_child_lists():
    # fm-5wq.31 work counter: after an edge change among already-projected
    # members, Scene.mobjects reads the moved list only. The previous
    # projection read every member's `submobjects` on every such read.
    # The projection takes each list from the member's own instance dict
    # (fm-siot), so the reads are counted through a property kept under
    # another key: with no `submobjects` entry in the dict, ordinary access
    # is the projection's only way to the list.
    reads = []

    class Counted(m.VGroup):
        @property
        def submobjects(self):
            reads.append(self)
            return self.__dict__["_counted_submobjects"]

        @submobjects.setter
        def submobjects(self, value):
            self.__dict__["_counted_submobjects"] = value

    leaves = [Counted() for _ in range(40)]
    root = Counted(*leaves)
    scene = m.Scene()
    scene.add(root)
    scene.mobjects
    leaves[3].add(leaves[4])  # a bound member gains a second parent
    reads.clear()
    scene.mobjects
    assert reads == [leaves[3]], len(reads)


def projection_runs_no_authored_submobjects_getter():
    # fm-siot: Scene.mobjects runs inside per-frame admission, which must
    # run no authored code. A member's list is read from its own instance
    # dict, so neither a `submobjects` property over that entry nor an
    # authored __getattribute__ runs when the projection re-reads it.
    reads = []

    class Property(m.VGroup):
        @property
        def submobjects(self):
            reads.append("property")
            return self.__dict__["submobjects"]

        @submobjects.setter
        def submobjects(self, value):
            self.__dict__["submobjects"] = value

    class Intercepting(m.VGroup):
        def __getattribute__(self, name):
            if name == "submobjects":
                reads.append("__getattribute__")
            return object.__getattribute__(self, name)

    for cls in (Property, Intercepting):
        parents = [cls(m.Square()) for _ in range(3)]
        scene = m.Scene()
        scene.add(*parents)
        scene.mobjects
        parents[1].add(m.Circle())  # an edge change, so the list is re-read
        reads.clear()
        roots = [mob for mob in scene.mobjects if mob is not scene.frame]
        assert len(roots) == 3 and all(a is b for a, b in zip(roots, parents))
        assert reads == [], (cls.__name__, reads)
        assert len(parents[1].submobjects) == 2


def camera_pose_and_callbacks():
    scene = m.Scene()
    frame, core, events = scene.frame, scene.frame._core, []
    core.set_orientation((0., 0., 1., 0.))
    core.make_orientation_default()
    core.set_orientation((0., 1., 0., 0.))
    core.set_euler_axes("zxy")
    core.set_center((2., -1., 3.))
    core.set_shape((12., 7.))
    core.set_field_of_view(.6)
    def rotate(obj, dt):
        events.append(dt)
    frame.add_updater(rotate, call=False)
    expected = (tuple(core.center()), core.shape(), tuple(core.orientation()), core.field_of_view())
    state = scene.get_state()
    frame.shift(3 * m.RIGHT).scale(.5).set_theta(.7)
    core.set_euler_axes("zxz")
    core.set_field_of_view(.9)
    core.make_orientation_default()
    frame.updaters.clear()
    assert not state.mobjects_match(scene.get_state())
    state.restore_scene(scene)
    assert scene.frame is frame and frame._core is core
    for actual, saved in zip((core.center(), core.shape(), core.orientation(), core.field_of_view()), expected):
        close(actual, saved)
    assert core.euler_axes() == "zxy"
    restored_default = copy.copy(core)
    restored_default.to_default_state()
    close(restored_default.orientation(), (0., 0., 1., 0.))
    assert len(frame.updaters) == 1 and frame.updaters[0] is rotate
    assert scene.mobjects == [frame]

    # Camera.init_frame replaces the rendered view without rebinding the
    # historical scene alias or adding the replacement as a drawable root.
    scene = m.Scene()
    alias, camera = scene.frame, scene.camera
    camera.reset_pixel_shape(96, 54)
    camera.init_frame(frame_shape=(64 / 9, 4), center_point=(2, 1, 0))
    active, active_core = camera.frame, camera.frame._core
    active.add_updater(rotate, call=False)
    active.label = {"offset": np.array([1., 2.])}
    square = m.Square(fill_color=m.RED, fill_opacity=1, stroke_width=0).move_to((2, 1, 0))
    scene.add(square)
    expected_pixels = camera.capture_snapshot(*scene.mobjects).pixels()
    records = active.data.copy()
    state = scene.get_state()
    active.shift(3 * m.LEFT).scale(.5)
    active.updaters.clear()
    active.label["offset"][:] = 9
    camera.init_frame(center_point=(-3, -2, 0))
    assert camera.capture_snapshot(*scene.mobjects).pixels() != expected_pixels
    state.restore_scene(scene)
    assert scene.frame is alias and camera.frame is active and active._core is active_core
    assert active not in scene.mobjects and alias in scene.mobjects
    close(active.get_center(), (2, 1, 0))
    close(active.get_shape(), (64 / 9, 4))
    np.testing.assert_array_equal(active.data, records)
    np.testing.assert_array_equal(active.label["offset"], [1., 2.])
    assert active.updaters == [rotate]
    assert camera.capture_snapshot(*scene.mobjects).pixels() == expected_pixels


def native_clock_and_bytes():
    scene, square = m.Scene(), m.Square()
    scene.add(square)
    scene.wait(.125)
    scene.num_plays = 7
    state = scene.get_state()
    assert state._checkpoint
    before = scene.get_time()
    scene.wait(.125)
    scene.num_plays = 99
    square.shift(3 * m.RIGHT)
    state.restore_scene(scene)
    assert scene.get_time() == before and scene.num_plays == 7
    close(square.get_center(), m.ORIGIN)
    assert bytes(scene._checkpoint_bytes()) == state._checkpoint


def repeated_history():
    scene, square = m.Scene(), m.Square()
    scene.add(square)
    alias = scene.frame
    scene.camera.init_frame()
    frame, core = scene.camera.frame, scene.camera.frame._core
    for x in (0., 1., 2.):
        square.set_x(x)
        frame.set_x(x / 2)
        scene.save_state()
    square.set_x(3.)
    frame.set_x(1.5)
    for x in (2., 1., 0.):
        scene.undo()
        close(square.get_x(), x)
        close(frame.get_x(), x / 2)
    for x in (1., 2., 3.):
        scene.redo()
        close(square.get_x(), x)
        close(frame.get_x(), x / 2)
    assert scene.frame is alias and scene.camera.frame is frame and frame._core is core


def history_branch_and_limit():
    scene, square = m.Scene(), m.Square()
    scene.add(square)
    undo, redo = scene.undo_stack, scene.redo_stack
    scene.save_state()
    scene.save_state()
    assert len(undo) == 1
    square.shift(m.RIGHT)
    scene.undo()
    assert len(redo) == 1
    square.shift(2 * m.UP)
    scene.save_state()
    assert scene.redo_stack is redo and not redo
    scene.max_num_saved_states = 2
    for _ in range(4):
        square.shift(m.RIGHT)
        scene.save_state()
    assert scene.undo_stack is undo and len(undo) == 2
    scene.max_num_saved_states = 0
    scene.save_state()
    assert not undo and not redo


def rejected_checkpoint_preserves_history():
    scene, square = m.Scene(), m.Square()
    scene.add(square)
    scene.save_state()
    state = scene.undo_stack[-1]
    state._checkpoint = b"deliberately-invalid-checkpoint"
    square.shift(m.RIGHT)
    undo, redo = tuple(scene.undo_stack), tuple(scene.redo_stack)
    try:
        scene.undo()
    except Exception:
        pass
    else:
        raise AssertionError("native checkpoint decoder must reject malformed bytes")
    assert len(scene.undo_stack) == len(undo)
    assert all(a is b for a, b in zip(scene.undo_stack, undo))
    assert tuple(scene.redo_stack) == redo
    close(square.get_center(), m.RIGHT)


def foreign_owner_refusal():
    source, target = m.Scene(), m.Scene()
    a, b = m.Square(), m.Square().shift(3 * m.RIGHT)
    source.add(a)
    target.add(b)
    state = source.get_state()
    try:
        state.restore_scene(target)
    except m._ForeignStageError as error:
        assert "another Scene" in str(error)
    else:
        raise AssertionError("a checkpoint cannot be restored into another arena")
    close(a.get_center(), m.ORIGIN)
    close(b.get_center(), 3 * m.RIGHT)
    assert source.mobjects[1] is a and target.mobjects[1] is b


def ignored_camera():
    scene, square = m.Scene(), m.Square()
    scene.add(square)
    state = m.SceneState(scene, ignore=[scene.frame])
    assert state._checkpoint is not None
    scene.frame.shift(2 * m.RIGHT)
    scene.wait(.125)
    square.shift(m.UP)
    state.restore_scene(scene)
    close(scene.frame.get_center(), 2 * m.RIGHT)
    close(square.get_center(), m.ORIGIN)
    assert scene.get_time() == state.time
    # The ignored frame was not saved, so the restore leaves it unlisted; the
    # Reference's list after this restore is [Square] (fm-6l2i).
    assert scene.mobjects == [square]


def rendered_restore():
    class Original(m.Scene):
        default_camera_config = dict(resolution=(96, 54), fps=8)
        def construct(self):
            self.subject = m.Square(side_length=1, fill_color=m.WHITE,
                                    fill_opacity=1, stroke_width=0)
            self.subject.shift(2 * m.LEFT + m.UP)
            self.add(self.subject)

    class Restored(Original):
        def construct(self):
            super().construct()
            self.save_state()
            self.subject.shift(4 * m.RIGHT).set_fill(m.RED)
            self.frame.shift(m.RIGHT).scale(.5)
            self.undo()

    directory = Path(tempfile.mkdtemp(prefix="fmn-scene-state-"))
    original = render_scene(Original, directory / "original.y4m", threads=1)
    restored = render_scene(Restored, directory / "restored.y4m", threads=4)
    assert original.frame_count == restored.frame_count == 1
    expected = original.destination.read_bytes()
    actual = restored.destination.read_bytes()
    assert actual == expected, "restored geometry/style/camera must render the original view"
    header, payload = actual.split(b"\n", 1)
    assert header == b"YUV4MPEG2 W96 H54 F8:1 Ip A1:1 C420mpeg2"
    assert payload[:6] == b"FRAME\n" and len(payload) == 6 + 96 * 54 * 3 // 2
    luma = np.frombuffer(payload[6:6 + 96 * 54], dtype=np.uint8).reshape(54, 96)
    ys, xs = np.nonzero(luma > 200)
    assert len(xs) > 10 and xs.mean() < 48 and ys.mean() < 27
    assert original.certified is False and restored.certified is False
    print("scene snapshot rendering artifacts:", directory)


def numeric_history_restores_values_and_rendered_glyphs():
    scene = m.Scene()
    scene.camera.reset_pixel_shape(160, 90)
    frame, core = scene.frame, scene.frame._core
    number = m.DecimalNumber(1.25)
    scene.add(number)
    def pixels():
        return bytes(scene.camera.capture_snapshot(*scene.mobjects).pixels())
    original = pixels()
    scene.save_state()
    number.set_value(99)
    edited = pixels()
    assert original != edited
    for _ in range(4):
        scene.undo()
        close(number.get_value(), 1.25)
        assert number.num_string == "1.25" and pixels() == original
        scene.redo()
        close(number.get_value(), 99)
        assert number.num_string == "99.00" and pixels() == edited
        # A camera helper allocated in an earlier history generation can
        # occupy a restored glyph's handle. Copies must resolve every source
        # through the restored family identities, including after repeated
        # undo/redo, rather than treating a glyph as that old camera helper.
        copied = number.copy()
        assert [type(mob) for mob in copied.get_family()] == [type(mob) for mob in number.get_family()]
        for live, saved in zip(number.get_family(), copied.get_family()):
            np.testing.assert_array_equal(live.get_points(), saved.get_points())
        camera_copy = frame.copy()
        assert camera_copy._core is not core
        camera_copy.shift(m.RIGHT)
        close(frame.get_center(), m.ORIGIN)
        assert scene.frame is frame and frame._core is core and frame.get_num_points() == 5
    scene.undo()
    number.increment_value(.75)
    close(number.get_value(), 2.)
    assert number.num_string == "2.00" and pixels() != original


def family_reseating_rejects_mismatched_python_children():
    scene = m.Scene()
    child, other = m.Square(), m.Circle()
    group = m.Group(child)
    scene.add(group, other)
    roots = tuple(scene.mobjects)
    checkpoint = bytes(scene._checkpoint_bytes())
    group.submobjects._replace_projection([other])
    try:
        try:
            scene._reseat_engine_roots(*roots, family=True)
        except RuntimeError as error:
            assert "restored engine children" in str(error), str(error)
        else:
            raise AssertionError("mismatched Python family must not replace native proxy identities")
    finally:
        group.submobjects._replace_projection([child])
    assert bytes(scene._checkpoint_bytes()) == checkpoint
    scene._reseat_engine_roots(*roots, family=True)
    assert scene.mobjects[1] is group and group[0] is child
    copied = group.copy()
    assert type(copied[0]) is type(child)
    np.testing.assert_array_equal(copied[0].get_points(), child.get_points())


def live_tex_source_maps_remain_editable_after_undo():
    scene, formula = m.Scene(), m.Tex("x=2")
    scene.add(formula)
    spans = copy.deepcopy(formula._string_sub_spans)
    paths = copy.deepcopy(formula._string_sub_paths)
    children = tuple(formula.submobjects)
    scene.save_state()
    number = formula.make_number_changeable(2)
    number.set_value(19)
    assert formula.string == r"x=\decimalmob"
    scene.undo()
    assert formula.string == formula.tex_string == "x=2"
    assert formula.tex_strings == ["x=2"]
    assert formula._string_sub_spans == spans and formula._string_sub_paths == paths
    assert all(a is b for a, b in zip(formula.submobjects, children))
    # The source selector must still target the restored glyph family, not
    # dangling paths from the newer decimal splice.
    replacement = formula.make_number_changeable(2)
    assert isinstance(replacement, m.DecimalNumber)
    replacement.set_value(17)
    close(replacement.get_value(), 17)
    assert formula.string == r"x=\decimalmob"


def matrix_entry_tables_and_live_values_restore_together():
    scene, matrix = m.Scene(), m.DecimalMatrix([[1., 2.], [3., 4.]])
    scene.add(matrix)
    entries = tuple(matrix.elements)
    matrix.array_aliases = np.empty((2, 2), dtype=object)
    for index, entry in enumerate(entries):
        matrix.array_aliases.flat[index] = entry
    state = scene.get_state()
    matrix.float_matrix[0][0] = 99
    entries[0].set_value(99)
    matrix.mob_matrix[0][0] = entries[-1]
    matrix.array_aliases[0, 0] = entries[-1]
    matrix.elements.reverse()
    matrix.ellipses.append(entries[-1])
    state.restore_scene(scene)
    assert matrix.float_matrix == [[1., 2.], [3., 4.]]
    assert not matrix.ellipses
    assert all(a is b for a, b in zip(matrix.elements, entries))
    assert matrix.mob_matrix[0][0] is entries[0]
    assert matrix.array_aliases[0, 0] is entries[0]
    close(entries[0].get_value(), 1.)
    # The restored indexes drive the next actual authoring operation.
    matrix.swap_entries_for_ellipses(row_index=0)
    assert matrix.ellipses and len(matrix.elements) < len(entries)
    # NumPy object arrays take no part in cyclic GC. The live matrix and the
    # snapshot's saved copy each hold an array whose entries' parents lead
    # back to their matrix, so neither family could be collected and both
    # would fail the embedded owner-thread teardown check. Break both cycles.
    matrix.array_aliases = None
    state.mobjects_to_copies[matrix].array_aliases = None


def shared_owned_data_cycles_and_camera_attributes_roundtrip():
    scene, left, right = m.Scene(), m.Square(), m.Circle()
    scene.add(left, right)
    shared = {"values": [1, 2]}
    shared["self"] = shared
    left.model = right.model = scene.frame.model = shared
    left.partner, right.partner = right, left
    left.lookup = np.empty(2, dtype=object)
    left.lookup[0], left.lookup[1] = right, shared
    state = scene.get_state()
    shared["values"][:] = [99]
    left.partner = left
    right.new_attribute = "after snapshot"
    scene.frame.model = None
    for _ in range(2):
        state.restore_scene(scene)
        assert left.model is right.model is scene.frame.model
        assert left.model["self"] is left.model
        assert left.model["values"] == [1, 2]
        assert left.partner is right and right.partner is left
        assert left.lookup[0] is right and left.lookup[1] is left.model
        assert not hasattr(right, "new_attribute")
        left.model["values"].append(3)
    # The left -> object array -> right -> partner -> left cycle runs
    # through an array cyclic GC cannot traverse; break it explicitly so
    # the scene's proxies die with their owner thread.
    left.lookup = None


def attribute_only_edits_are_real_history_entries():
    scene, square = m.Scene(), m.Square()
    scene.add(square)
    square.payload = {"value": 1}
    scene.save_state()
    scene.save_state()
    assert len(scene.undo_stack) == 1
    first = scene.undo_stack[-1]
    square.payload["value"] = 2
    scene.save_state()
    assert len(scene.undo_stack) == 2
    second = scene.undo_stack[-1]
    assert first != second and first.n_changes(second) == 1
    # Captures remain immutable despite later edits to the live source.
    square.payload["value"] = 3
    assert first.n_changes(second) == 1
    scene.undo(); assert square.payload["value"] == 2
    scene.undo(); assert square.payload["value"] == 1
    scene.redo(); assert square.payload["value"] == 2
    scene.redo(); assert square.payload["value"] == 3


def undo_restores_inputs_seen_by_the_next_scene_updater():
    scene, square, observed = m.Scene(), m.Square(), []
    square.motion = {"speed": 1.}
    def update(obj, dt):
        observed.append(obj.motion["speed"])
        obj.shift(obj.motion["speed"] * dt * m.RIGHT)
    square.add_updater(update, call=False)
    scene.add(square)
    state = scene.get_state()
    square.motion["speed"] = 20.
    scene.update(.25)
    close(square.get_x(), 5.)
    state.restore_scene(scene)
    assert square.updaters[0] is update
    scene.update(.25)
    close(square.get_x(), .25)
    assert observed[-1] == 1.
    # The Python closure itself is deliberately not rolled back.
    assert 20. in observed


def malformed_python_projection_refuses_before_geometry_restore():
    scene, square = m.Scene(), m.Square()
    scene.add(square)
    square.value = [1]
    scene.save_state()
    state = scene.undo_stack[-1]
    square.shift(m.RIGHT)
    square.value[:] = [2]
    del state._attributes[id(square)]
    undo, redo = tuple(scene.undo_stack), tuple(scene.redo_stack)
    try:
        scene.undo()
    except ValueError as error:
        assert "captured family" in str(error)
    else:
        raise AssertionError("incomplete Python projection must fail before native mutation")
    close(square.get_center(), m.RIGHT)
    assert square.value == [2]
    assert all(a is b for a, b in zip(undo, scene.undo_stack))
    assert tuple(scene.redo_stack) == redo


def capture_refusal_preserves_history_and_native_arena():
    from unittest.mock import patch
    from fmn_python import scene_attributes
    scene, square = m.Scene(), m.Square()
    scene.add(square)
    square.payload = np.arange(4)
    scene.save_state()
    square.shift(m.RIGHT)
    before = bytes(scene._checkpoint_bytes())
    undo, redo = tuple(scene.undo_stack), tuple(scene.redo_stack)
    with patch.object(scene_attributes, "_MAX_BYTES", 1):
        try:
            scene.save_state()
        except ValueError as error:
            assert "budget" in str(error)
        else:
            raise AssertionError("oversized owned state must be rejected before copying native objects")
    assert bytes(scene._checkpoint_bytes()) == before
    assert all(a is b for a, b in zip(undo, scene.undo_stack))
    assert tuple(scene.redo_stack) == redo


def ignored_camera_keeps_its_authored_attributes():
    scene, square = m.Scene(), m.Square()
    scene.add(square)
    scene.frame.label = [1]
    square.label = [1]
    state = m.SceneState(scene, ignore=[scene.frame])
    scene.frame.label[:] = [2]
    square.label[:] = [2]
    state.restore_scene(scene)
    assert scene.frame.label == [2] and square.label == [1]


CASES = (
    captured_families_styles_and_arrays, shared_child_identity, updater_restoration,
    ordered_roots, constructor_z_index_sets_the_root_and_orders_scene_add,
    scene_mobjects_follow_every_structural_change,
    native_only_edits_reach_python_through_scene_mobjects,
    projection_rereads_only_moved_child_lists,
    projection_runs_no_authored_submobjects_getter,
    camera_pose_and_callbacks, native_clock_and_bytes,
    repeated_history, history_branch_and_limit, rejected_checkpoint_preserves_history,
    foreign_owner_refusal, ignored_camera, rendered_restore,
    numeric_history_restores_values_and_rendered_glyphs,
    family_reseating_rejects_mismatched_python_children,
    live_tex_source_maps_remain_editable_after_undo,
    matrix_entry_tables_and_live_values_restore_together,
    shared_owned_data_cycles_and_camera_attributes_roundtrip,
    attribute_only_edits_are_real_history_entries,
    undo_restores_inputs_seen_by_the_next_scene_updater,
    malformed_python_projection_refuses_before_geometry_restore,
    capture_refusal_preserves_history_and_native_arena,
    ignored_camera_keeps_its_authored_attributes,
)
assert len(CASES) == 27
for case in CASES:
    case()
    print("scene snapshot acceptance:", case.__name__)
print(f"scene snapshot acceptance: {len(CASES)} cases passed")
