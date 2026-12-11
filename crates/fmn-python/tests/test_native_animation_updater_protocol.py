"""Production native-driver lowering and updater ownership, with a core double.

This suite does not execute Rust, render frames, or prove native arithmetic.
"""
import ast
import types
import unittest
from pathlib import Path

from test_animation_updater_protocol import adapter, environment
from fmn_python.updater_dispatch import install_updater_dispatch

ROOT = Path(__file__).resolve().parents[1]


def public_dispatch_environment():
    """Run the full shipping dispatcher with explicit native-slot storage.

    A recursive native call snapshots each current child list, like Stage's
    updater walk. It deliberately does not reuse the host's earlier traversal;
    deciding when that shortcut is equivalent is the production adapter's job.
    """
    native = types.SimpleNamespace(native_calls=[], ticks=[])

    class Mobject:
        def __init__(self, name, *children, native_slot=False):
            self.name = name
            self.submobjects = list(children)
            self.updaters = []
            self.suspended = False
            self.native_slot = native_slot
            self.native_callback = None

        def _is_bound(self):
            return False

        def _is_updating_suspended(self):
            return self.suspended

        def has_updaters(self):
            return bool(self.updaters) or any(child.has_updaters() for child in self.submobjects)

        def _has_native_updaters_in_family(self):
            return self.native_slot or any(child._has_native_updaters_in_family()
                                           for child in self.submobjects)

        def add_updater(self, callback, call=True):
            self.updaters.append(callback)
            if call:
                self.update(0.)
            return self

        def _dispatch_updater(self, callback, dt):
            callback(self, dt)

        def _update_native_mobject(self, dt, recurse):
            native.native_calls.append((self.name, dt, recurse))

            def visit(member, descend):
                if member.suspended:
                    return
                if descend:
                    for child in list(member.submobjects):
                        visit(child, True)
                if member.native_slot:
                    if member.native_callback is not None:
                        member.native_callback(member, dt)
                    native.ticks.append((member.name, dt))

            visit(self, recurse)

    class Core:
        @property
        def time(self):
            return self.__dict__.get('_time', 0.)

        @time.setter
        def time(self, value):
            self._time = value

    class Scene(Core):
        def __init__(self, *roots):
            self.mobjects = list(roots)
            self.always_update_mobjects = False

        def update_frame(self, dt=0., force_draw=False):
            self.time += dt
            self.update_mobjects(dt)

        def add_sound(self, *args):
            pass

    def family(root):
        yield root
        for child in root.submobjects:
            yield from family(child)

    def public_update_scan(pending, helpers):
        # Model _public_update_scan's native caching decisions, not just its
        # result. In particular, an instance holding a named hook is checked
        # individually; otherwise its class may reuse an earlier verdict.
        (mobject, hook_names, child_protocols, instance_dict, plain,
         member_changed, submobjects_kept, container_changed, generic) = helpers
        pending, seen = list(pending), set()
        visible, classes, kept, containers = {}, {}, {}, {}

        def cached(table, kind, decide):
            key = id(kind)
            if key not in table:
                table[key] = decide()
            return table[key]

        def own_dictionary(obj):
            if not cached(visible, type(obj), lambda: plain(type(obj))):
                return None
            try:
                return instance_dict(obj, '__dict__')
            except AttributeError:
                return None

        while pending:
            member = pending.pop()
            if id(member) in seen:
                continue
            seen.add(id(member))
            if not isinstance(member, mobject):
                return True
            own = own_dictionary(member)
            if own is not None and not dict.keys(own).isdisjoint(hook_names):
                changed = member_changed(member)
            else:
                changed = cached(classes, type(member), lambda: member_changed(member))
            if changed or not cached(kept, type(member), lambda: submobjects_kept(type(member))):
                return True
            children = member.submobjects
            methods = child_protocols.get(type(children))
            if methods is None:
                return True
            own = own_dictionary(children)
            if own is not None and not dict.keys(own).isdisjoint(methods):
                changed = container_changed(children, methods)
            else:
                changed = cached(containers, type(children),
                                 lambda: container_changed(children, methods))
            if changed:
                return True
            pending.extend(children)
        return False

    native.Mobject, native.Scene, native._SceneCore = Mobject, Scene, Core
    native._family_preorder = family
    native._public_update_scan = public_update_scan
    install_updater_dispatch(native)
    return native


class PublicNativeSnapshotTests(unittest.TestCase):
    def setUp(self):
        self.native = public_dispatch_environment()
        self.Mobject = self.native.Mobject

    def dot(self, name):
        return self.Mobject(name, native_slot=True)

    def test_plain_callback_replacement_uses_the_host_child_snapshot(self):
        a, b, c = [self.dot(name) for name in ('a', 'b', 'c')]
        root = self.Mobject('root', a, b)
        root.add_updater(lambda obj, dt: obj.submobjects.__setitem__(slice(None), [a, c]),
                         call=False)
        root.update(.25)
        self.assertEqual(self.native.ticks, [('a', .25), ('b', .25)])
        self.native.ticks.clear()
        root.update(.5)
        self.assertEqual(self.native.ticks, [('a', .5), ('c', .5)])
        self.assertEqual(self.native.native_calls[-1], ('root', .5, True))

    def test_same_length_reordering_does_not_reorder_native_slots(self):
        a, b = self.dot('a'), self.dot('b')
        root = self.Mobject('root', a, b)
        root.add_updater(lambda obj, dt: obj.submobjects.reverse(), call=False)
        root.update(.25)
        self.assertEqual(self.native.ticks, [('a', .25), ('b', .25)])

    def test_later_sibling_edit_cannot_replace_an_already_visited_subtree(self):
        a, b, c = [self.dot(name) for name in ('a', 'b', 'c')]
        earlier, later = self.Mobject('earlier', a), self.Mobject('later', b)
        later.add_updater(lambda obj, dt: earlier.submobjects.__setitem__(slice(None), [c]),
                          call=False)
        root = self.Mobject('root', earlier, later)
        root.update(.25)
        self.assertEqual(self.native.ticks, [('a', .25), ('b', .25)])

    def test_each_parent_takes_its_snapshot_when_its_own_pass_begins(self):
        a, b, c = [self.dot(name) for name in ('a', 'b', 'c')]
        earlier, later = self.Mobject('earlier', a), self.Mobject('later', b)
        earlier.add_updater(lambda obj, dt: later.submobjects.__setitem__(slice(None), [c]),
                            call=False)
        root = self.Mobject('root', earlier, later)
        root.update(.25)
        self.assertEqual(self.native.ticks, [('a', .25), ('c', .25)])
        self.assertEqual(self.native.native_calls, [('root', .25, True)])

    def test_shared_descendants_keep_every_original_path_visit(self):
        shared, newcomer = self.dot('shared'), self.dot('newcomer')
        left, right = self.Mobject('left', shared), self.Mobject('right', shared)
        left.add_updater(lambda obj, dt: obj.submobjects.__setitem__(slice(None), [newcomer]),
                         call=False)
        self.Mobject('root', left, right).update(.25)
        self.assertEqual(self.native.ticks, [('shared', .25), ('shared', .25)])

    def test_later_scene_root_edit_uses_the_earlier_root_snapshot(self):
        a, b, c = [self.dot(name) for name in ('a', 'b', 'c')]
        first, second = self.Mobject('first', a), self.Mobject('second', b)
        second.add_updater(lambda obj, dt: first.submobjects.__setitem__(slice(None), [c]),
                           call=False)
        self.native.Scene(first, second).update_mobjects(.25)
        self.assertEqual(self.native.ticks, [('a', .25), ('b', .25)])

    def test_plain_callbacks_own_the_released_frame_and_zero_dt_pass(self):
        for dt in (0., .25):
            with self.subTest(dt=dt):
                self.native.ticks.clear()
                a, b, c = [self.dot(name) for name in ('a', 'b', 'c')]
                root = self.Mobject('root', a, b)
                callbacks = []

                def replace(obj, dt):
                    callbacks.append(dt)
                    obj.submobjects = [a, c]

                root.add_updater(replace, call=False)
                scene = self.native.Scene(root)
                self.assertTrue(scene._fmn_requires_public_scene_update())
                self.assertEqual(callbacks, [])
                # True tells the native frame cursor that both phases are
                # complete, so it must not tick native slots a second time.
                self.assertTrue(scene._fmn_dispatch_public_scene_update(dt))
                self.assertEqual(callbacks, [dt])
                self.assertEqual(self.native.ticks, [('a', dt), ('b', dt)])

    def test_pending_python_family_also_requires_the_public_boundary(self):
        child = self.dot('child')
        callbacks = []
        child.add_updater(lambda obj, dt: callbacks.append(dt), call=False)
        root = self.Mobject('root', child)
        self.assertTrue(self.native.Scene()._fmn_requires_public_scene_update([root]))
        self.assertEqual(callbacks, [])
        self.assertEqual(self.native.native_calls, [])

    def test_native_only_scene_keeps_native_scheduler_ownership(self):
        root = self.Mobject('root', self.dot('child'))
        scene = self.native.Scene(root)
        self.assertFalse(scene._fmn_requires_public_scene_update())
        self.assertFalse(scene._fmn_dispatch_public_scene_update(.25))
        self.assertEqual(self.native.native_calls, [])

    def test_admission_does_not_cache_callback_presence_for_a_class(self):
        for reverse in (False, True):
            with self.subTest(reverse=reverse):
                empty, active = self.dot('empty'), self.dot('active')
                callback = lambda obj, dt: None
                active.add_updater(callback, call=False)
                children = [empty, active]
                if reverse:
                    children.reverse()
                scene = self.native.Scene(self.Mobject('root', *children))
                self.assertTrue(scene._fmn_requires_public_scene_update())
                active.updaters.clear()
                self.assertFalse(scene._fmn_requires_public_scene_update())
                empty.add_updater(callback, call=False)
                self.assertTrue(scene._fmn_requires_public_scene_update())

    def test_admission_conservatively_handles_missing_updater_storage(self):
        child = self.dot('child')
        del child.updaters
        scene = self.native.Scene(self.Mobject('root', child))
        self.assertTrue(scene._fmn_requires_public_scene_update())
        self.assertEqual(self.native.native_calls, [])

    def test_admission_does_not_evaluate_opaque_updater_storage(self):
        calls = []

        class Opaque(list):
            def __bool__(self):
                calls.append('bool')
                return True

            def __len__(self):
                calls.append('len')
                return super().__len__()

            def __iter__(self):
                calls.append('iter')
                return super().__iter__()

        child = self.dot('child')
        child.updaters = Opaque()
        scene = self.native.Scene(self.Mobject('root', child))
        self.assertTrue(scene._fmn_requires_public_scene_update())
        self.assertEqual(calls, [])

        class Property(self.Mobject):
            @property
            def updaters(self):
                calls.append('getter')
                return self._updaters

            @updaters.setter
            def updaters(self, value):
                self._updaters = value

        scene = self.native.Scene(Property('property'))
        self.assertTrue(scene._fmn_requires_public_scene_update())
        self.assertEqual(calls, [])

    def test_snapshot_validation_does_not_repeat_authored_child_iteration(self):
        calls = []

        class Children(list):
            def __iter__(self):
                calls.append('iter')
                return super().__iter__()

        root = self.Mobject('root')
        root.submobjects = Children([self.dot('child')])
        root.add_updater(lambda obj, dt: None, call=False)
        root.update(.25)
        self.assertEqual(calls, ['iter'])
        self.assertEqual(self.native.ticks, [('child', .25)])

    def test_snapshot_validation_uses_identity_without_authored_equality(self):
        class Comparable(self.Mobject):
            def __eq__(self, other):
                raise AssertionError('native snapshot validation must use identity')

        old = Comparable('old', native_slot=True)
        new = Comparable('new', native_slot=True)
        root = self.Mobject('root', old)
        root.add_updater(lambda obj, dt: setattr(obj, 'submobjects', [new]), call=False)
        root.update(.25)
        self.assertEqual(self.native.ticks, [('old', .25)])

    def test_unchanged_family_keeps_one_recursive_native_call(self):
        a, b = self.dot('a'), self.dot('b')
        root = self.Mobject('root', self.Mobject('branch', a), b)
        root.add_updater(lambda obj, dt: setattr(obj, 'value', dt), call=False)
        root.update(.25)
        self.assertEqual(self.native.ticks, [('a', .25), ('b', .25)])
        self.assertEqual(self.native.native_calls, [('root', .25, True)])

    def test_nonrecursive_pass_does_not_admit_children_after_a_callback(self):
        a, b = self.dot('a'), self.dot('b')
        root = self.dot('root')
        root.submobjects.append(a)
        root.add_updater(lambda obj, dt: obj.submobjects.append(b), call=False)
        root.update(.25, recurse=False)
        self.assertEqual(self.native.ticks, [('root', .25)])
        self.assertEqual(self.native.native_calls, [('root', .25, False)])

    def test_removed_child_still_obeys_its_original_ancestors_suspension(self):
        a, b = self.dot('a'), self.dot('b')
        root = self.Mobject('root', a)

        def replace_and_suspend(obj, dt):
            obj.submobjects[:] = [b]
            obj.suspended = True

        root.add_updater(replace_and_suspend, call=False)
        root.update(.25)
        self.assertEqual(self.native.ticks, [])
        self.assertEqual(self.native.native_calls, [])

    def test_late_resume_does_not_admit_a_pruned_descendant(self):
        leaf = self.dot('leaf')
        branch = self.Mobject('branch', leaf, native_slot=True)
        branch.suspended = True
        root = self.Mobject('root', branch)
        root.add_updater(lambda obj, dt: setattr(branch, 'suspended', False), call=False)
        root.update(.25)
        self.assertEqual(self.native.ticks, [('branch', .25)])
        root.update(.5)
        self.assertEqual(self.native.ticks, [('branch', .25), ('leaf', .5), ('branch', .5)])

    def test_earlier_native_slot_can_suspend_remaining_recorded_entries(self):
        a, b, c = [self.dot(name) for name in ('a', 'b', 'c')]
        root = self.Mobject('root', a, b)
        root.add_updater(lambda obj, dt: setattr(obj, 'submobjects', [c]), call=False)
        a.native_callback = lambda obj, dt: setattr(root, 'suspended', True)
        root.update(.25)
        self.assertEqual(self.native.ticks, [('a', .25)])
        self.assertEqual(self.native.native_calls, [('a', .25, False)])

    def test_host_failure_discards_the_recorded_native_pass(self):
        a, b = self.dot('a'), self.dot('b')
        root = self.Mobject('root', a)
        error = RuntimeError('authored callback failed')

        def replace_and_fail(obj, dt):
            obj.submobjects[:] = [b]
            raise error

        root.add_updater(replace_and_fail, call=False)
        with self.assertRaises(RuntimeError) as caught:
            root.update(.25)
        self.assertIs(caught.exception, error)
        self.assertEqual(self.native.native_calls, [])
        root.updaters.clear()
        root.update(.5)
        self.assertEqual(self.native.ticks, [('b', .5)])

    def test_native_failure_never_replays_consumed_entries(self):
        a, b, c = [self.dot(name) for name in ('a', 'b', 'c')]
        root = self.Mobject('root', a, b)
        root.add_updater(lambda obj, dt: obj.submobjects.__setitem__(slice(None), [c]),
                         call=False)
        error = RuntimeError('native slot failed')

        def fail(obj, dt):
            raise error

        b.native_callback = fail
        with self.assertRaises(RuntimeError) as caught:
            root.update(.25)
        self.assertIs(caught.exception, error)
        self.assertEqual(self.native.ticks, [('a', .25)])
        root.updaters.clear()
        root.update(.5)
        self.assertEqual(self.native.ticks, [('a', .25), ('c', .5)])


def native_environment():
    native = environment()
    g = vars(native)
    class NativeOnly(native.Animation):
        _native_kind = "v_show_passing_flash"
        _target_attr = "path"
        def _native_target(self):
            return getattr(self, "path", None)
        def _native_params(self):
            return {"time_width": .3}
    class CameraFrame(native.Mobject):
        pass
    native.NativeOnly, native.CameraFrame = NativeOnly, CameraFrame
    native.Mobject._is_bound = lambda self:self._scene is not None
    def clear(self, recurse=True):
        for member in self.get_family() if recurse else [self]:
            member.updaters.clear()
        return self
    native.Mobject.clear_updaters = clear
    class Core:
        def __init__(self, spec):
            self.spec = spec
            self.anchor = spec[1]
            self.events = []
            self.initial = self.anchor.value
            self.duration = max(spec[3], spec[6].get("time_span", (0., 0.))[1])
            self.fail = None
        def event(self, name, *values):
            self.events.append((name, *values))
            if self.fail == name:
                raise RuntimeError("native " + name)
        def get_run_time(self):
            return self.duration
        def begin(self):
            self.initial = self.anchor.value
            self.anchor.animating = True
            self.event("begin")
            self.interpolate(0.)
        def interpolate(self, alpha):
            self.event("interpolate", alpha)
            self.anchor.value = self.initial + 4 * alpha
        def update_mobjects(self, dt):
            self.event("helpers", dt)
        def finish(self, scene):
            assert scene is self.anchor._scene
            self.event("finish")
            self.interpolate(1.)
            self.anchor.animating = False
        def clean_up_from_scene(self):
            raise AssertionError("persistent animation must not clean up scene membership")
        def abort(self):
            self.anchor.animating = False
            self.event("abort")
    class Scene:
        def __init__(self):
            self.roots, self.cores, self.adoptions = [], [], []
            self.fail = None
        def _adopt(self, mob):
            self.adoptions.append(mob)
            for member in mob.get_family():
                if member._scene is not None and member._scene is not self:
                    raise ValueError("foreign scene")
                member._scene = self
        def add(self, mob):
            self._adopt(mob)
            self.roots.append(mob)
        def _native_animation_driver(self, spec):
            if self.fail == "lower":
                raise RuntimeError("native lower")
            core = Core(spec)
            core.fail = self.fail
            self.cores.append(core)
            return core
    native.Scene = Scene
    path = ROOT / "python/manimlib_bootstrap.py"
    tree = ast.parse(path.read_text())
    leaf = next(n for n in tree.body if isinstance(n, ast.ClassDef) and n.name == "_NativeCompositionLeaf")
    exec(compile(ast.Module([leaf], []), str(path), "exec"), g)
    g["NativeLeaf"] = g["_NativeCompositionLeaf"]
    path = ROOT / "python/manimlib/_animation_semantics.py"
    tree = ast.parse(path.read_text())
    installer = next(n for n in tree.body if isinstance(n, ast.FunctionDef) and n.name == "_install_matching_parts")
    for name in ("native_rate", "PythonLeaf", "make_driver"):
        node = next(n for n in installer.body if isinstance(n, (ast.ClassDef, ast.FunctionDef)) and n.name == name)
        exec(compile(ast.Module([node], []), str(path), "exec"), g)
    g["_RATE_FUNC_NAMES"] = {g["smooth"]:"linear"}
    g["_composition_member_run_time"] = lambda a:a.get_run_time()
    g["_requires_python_animation"] = lambda a:not isinstance(a, NativeOnly)
    g["_fmn_make_animation_driver"] = g["make_driver"]
    adapter.install_animation_updaters(native)
    return native


class NativePersistentTests(unittest.TestCase):
    def setUp(self):
        self.native = native_environment()
        self.scene = self.native.Scene()
        self.mob = self.native.Mobject(2.)
        self.scene.add(self.mob)
    def attach(self, cycle=False, **kwargs):
        animation = self.native.NativeOnly(self.mob, **kwargs)
        result = self.native.turn_animation_into_updater(animation, cycle=cycle)
        self.assertIs(result, self.mob)
        return animation, self.scene.cores[-1]
    def test_uses_actual_native_factory_and_leaf_wrapper(self):
        animation, core = self.attach()
        self.assertEqual(core.spec[0], "v_show_passing_flash")
        self.assertIs(core.spec[1], self.mob)
        self.mob.update(.5).update(0.)
        self.assertEqual(self.mob.value, 4.)
        self.assertEqual(animation.total_time, .5)
        self.assertEqual(len(self.scene.cores), 1)
    def test_begin_and_registration_order(self):
        _, core = self.attach()
        self.assertEqual(core.events, [("begin",), ("interpolate", 0.), ("interpolate", 0.), ("helpers", 0.)])
    def test_native_parameters_and_effective_duration(self):
        _, core = self.attach(run_time=2., time_span=(1., 3.), lag_ratio=.4, rate_func="linear", suspend_mobject_updating=True)
        self.assertEqual(core.spec[3:6], (2., "linear", .4))
        self.assertFalse(core.spec[6]["suspend_mobject_updating"])
        self.assertEqual(core.spec[6]["time_span"], (1., 3.))
        self.mob.update(2.5).update(0.)
        self.assertTrue(self.mob.updaters)
        self.assertAlmostEqual(core.events[-2][1], 2.5 / 3.)
    def test_finish_once_without_scene_cleanup(self):
        _, core = self.attach(remover=True)
        roots = list(self.scene.roots)
        self.mob.update(1.).update(0.).update(100.)
        self.assertEqual(core.events.count(("finish",)), 1)
        self.assertEqual(self.scene.roots, roots)
        self.assertEqual(self.mob.value, 6.)
        self.assertFalse(self.mob.updaters)
    def test_finish_drops_native_driver_reference(self):
        self.attach()
        owner = self.mob.updaters[0]._fmn_persistent_controller
        self.mob.update(1.).update(0.)
        self.assertTrue(owner.closed)
        self.assertIsNone(owner.driver)
    def test_cycle_wrap_uses_one_retained_driver(self):
        _, core = self.attach(cycle=True)
        self.mob.update(2.25).update(0.)
        self.assertEqual(self.mob.value, 3.)
        self.assertEqual(core.events.count(("begin",)), 1)
        self.assertNotIn(("finish",), core.events)
    def test_negative_cycle_wrap(self):
        self.attach(cycle=True)
        self.mob.update(-.25).update(0.)
        self.assertEqual(self.mob.value, 5.)
    def test_native_lower_failure_has_no_registration(self):
        self.scene.fail = "lower"
        with self.assertRaisesRegex(RuntimeError, "lower"):
            self.attach()
        self.assertFalse(self.mob.updaters)
        self.assertFalse(self.mob.animating)
    def test_native_begin_failure_aborts(self):
        self.scene.fail = "begin"
        with self.assertRaisesRegex(RuntimeError, "begin"):
            self.attach()
        self.assertEqual(self.scene.cores[-1].events.count(("abort",)), 1)
        self.assertFalse(self.mob.animating)
    def test_native_interpolation_failure_aborts_and_detaches(self):
        _, core = self.attach()
        core.fail = "interpolate"
        with self.assertRaisesRegex(RuntimeError, "interpolate"):
            self.mob.update(.2)
        self.assertEqual(core.events.count(("abort",)), 1)
        self.assertFalse(self.mob.updaters)
    def test_native_helper_failure_aborts(self):
        _, core = self.attach()
        core.fail = "helpers"
        with self.assertRaisesRegex(RuntimeError, "helpers"):
            self.mob.update(.2)
        self.assertEqual(core.events.count(("abort",)), 1)
    def test_native_finish_failure_aborts(self):
        _, core = self.attach()
        self.mob.update(1.)
        core.fail = "finish"
        with self.assertRaisesRegex(RuntimeError, "finish"):
            self.mob.update(0.)
        self.assertFalse(self.mob.updaters)
        self.assertFalse(self.mob.animating)
    def test_explicit_remove_aborts_without_final_jump(self):
        _, core = self.attach()
        self.mob.update(.25).update(0.)
        updater, = self.mob.updaters
        self.mob.remove_updater(updater)
        self.assertEqual(self.mob.value, 3.)
        self.assertEqual(core.events.count(("abort",)), 1)
        self.assertNotIn(("finish",), core.events)
        self.assertIsNone(updater._fmn_persistent_controller.driver)
    def test_clear_releases_native_driver(self):
        _, core = self.attach()
        self.mob.clear_updaters()
        self.assertEqual(core.events.count(("abort",)), 1)
        self.assertFalse(self.mob.updaters)
    def test_clear_copy_does_not_abort_original(self):
        animation, core = self.attach()
        clone = self.mob.copy()
        clone.clear_updaters()
        self.assertNotIn(("abort",), core.events)
        self.mob.update(.4)
        self.assertEqual(animation.total_time, .4)
    def test_native_copy_does_not_advance_original(self):
        animation, core = self.attach()
        before = list(core.events)
        self.mob.copy().update(.5)
        self.assertEqual(core.events, before)
        self.assertEqual(animation.total_time, 0.)
    def test_duplicate_registration_is_rejected(self):
        animation, _ = self.attach()
        with self.assertRaisesRegex(RuntimeError, "already"):
            self.native.turn_animation_into_updater(animation)
        self.assertEqual(len(self.scene.cores), 1)
        self.assertEqual(len(self.mob.updaters), 1)
    def test_foreign_target_rejected_before_lowering(self):
        target = self.native.Mobject()
        self.native.Scene().add(target)
        animation = self.native.NativeOnly(self.mob, path=target)
        with self.assertRaisesRegex(ValueError, "multiple Scenes"):
            self.native.turn_animation_into_updater(animation)
        self.assertEqual(self.scene.cores, [])
    def test_foreign_extra_rejected_before_adoption(self):
        target = self.native.Mobject()
        self.native.Scene().add(target)
        animation = self.native.NativeOnly(self.mob, _native_extra_mobjects=(target,))
        with self.assertRaisesRegex(ValueError, "multiple Scenes"):
            self.native.turn_animation_into_updater(animation)
        self.assertEqual(self.scene.cores, [])
    def test_detached_targets_adopted_without_becoming_draw_roots(self):
        target = self.native.Mobject()
        animation = self.native.NativeOnly(self.mob, path=target)
        self.native.turn_animation_into_updater(animation)
        self.assertIs(target._scene, self.scene)
        self.assertEqual(self.scene.roots, [self.mob])
    def test_authored_begin_is_not_silently_discarded(self):
        animation = self.native.NativeOnly(self.mob)
        animation.begin = lambda:None
        with self.assertRaisesRegex(NotImplementedError, "authored lifecycle"):
            self.native.turn_animation_into_updater(animation)
        self.assertEqual(self.scene.cores, [])
    def test_native_nondefault_endpoint_not_silently_discarded(self):
        with self.assertRaisesRegex(NotImplementedError, "final_alpha"):
            self.attach(final_alpha_value=.3)
        self.assertEqual(self.scene.cores, [])
    def test_callbacks_retain_existing_live_lifecycle(self):
        animation = self.native.PerMember(self.mob, final_alpha_value=.3)
        self.native.turn_animation_into_updater(animation)
        self.mob.update(1.).update(0.)
        self.assertEqual(self.mob.value, 2.3)
        self.assertEqual(self.scene.cores, [])
    def test_cancellation_during_interpolation_stops_helper_phase(self):
        _, core = self.attach()
        updater, = self.mob.updaters
        core.interpolate = lambda alpha:self.mob.remove_updater(updater)
        before = len([e for e in core.events if e[0] == "helpers"])
        self.mob.update(.2)
        self.assertEqual(len([e for e in core.events if e[0] == "helpers"]), before)
    def test_preexisting_suspension_survives_abort(self):
        child = self.native.Mobject()
        child.suspended = True
        self.mob.submobjects.append(child)
        self.attach()
        self.mob.clear_updaters()
        self.assertTrue(child.suspended)
    def test_cleanup_error_keeps_original_failure(self):
        _, core = self.attach()
        original = RuntimeError("original")
        core.interpolate = lambda alpha:(_ for _ in ()).throw(original)
        core.abort = lambda:(_ for _ in ()).throw(ValueError("cleanup"))
        with self.assertRaises(RuntimeError) as caught:
            self.mob.update(.1)
        self.assertIs(caught.exception, original)
        self.assertTrue(original.__notes__)
        self.assertFalse(self.mob.updaters)
    def test_manual_cleanup_error_still_detaches(self):
        _, core = self.attach()
        core.abort = lambda:(_ for _ in ()).throw(ValueError("cleanup"))
        with self.assertRaisesRegex(ValueError, "cleanup"):
            self.mob.clear_updaters()
        self.assertFalse(self.mob.updaters)


if __name__ == "__main__":
    unittest.main()
