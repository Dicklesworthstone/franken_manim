"""Production phase dispatch over an explicit native-loop protocol fixture.

These tests cover public identity, MRO, admission and failure ownership. The
installed-wheel scene_execution suite separately exercises Choreo, exact frame
counts, camera motion and recorded output through the native phase controller.
"""
from __future__ import annotations

from types import MethodType
import unittest

import numpy as np

from test_scene_execution_protocol import environment, execution


KEY = "_fmn_scene_phase_dispatch"


def phases_environment():
    g = environment(install=False)
    g._np = np
    Scene = g.Scene

    def begin_animations(self, animations):
        self.events.append("direct-begin")
        for animation in animations:
            animation.begin()

    def progress_through_animations(self, animations):
        self.events.append("direct-progress")
        for animation in animations:
            animation.update_mobjects(.25)
            animation.interpolate(.25)

    def finish_animations(self, animations):
        self.events.append("direct-finish")
        for animation in animations:
            animation.finish()
            animation.clean_up_from_scene(self)

    class NativeLoop:
        def __init__(self, scene, callbacks):
            self.scene, self.callbacks = scene, callbacks
            self.state = "ready"
            self.aborted = False

        def begin(self):
            if self.state != "ready":
                raise AssertionError("the dispatcher repeated native begin")
            self.state = "beginning"
            self.scene.events.append("native-begin")
            for callback in self.callbacks:
                if callback is not None:
                    callback.begin()
            self.state = "begun"

        def progress(self):
            if self.state != "begun":
                raise AssertionError("native progress preceded begin")
            self.state = "progressing"
            self.scene.events.append("native-progress")
            for callback in self.callbacks:
                if callback is not None:
                    callback.update_mobjects(.25)
                    callback.interpolate(.25)
            self.state = "progressed"

        def finish(self):
            if self.state != "progressed":
                raise AssertionError("native finish preceded progress")
            self.state = "finishing"
            self.scene.events.append("native-finish")
            for callback in self.callbacks:
                if callback is not None:
                    callback.finish()
                    callback.clean_up_from_scene(self.scene)
            self.state = "finished"

    def native_play(self, specs, callbacks, camera, run_time, rate_func, lag_ratio):
        self._last_specs = specs
        self.loop = loop = NativeLoop(self, callbacks)
        dispatch = vars(self).get(KEY)
        self.used_phase_dispatch = dispatch is not None
        try:
            if dispatch is None:
                loop.begin()
                loop.progress()
                loop.finish()
            else:
                dispatch(loop)
        except BaseException:
            loop.aborted = True
            raise
        return [.25]

    Scene.begin_animations = begin_animations
    Scene.progress_through_animations = progress_through_animations
    Scene.finish_animations = finish_animations
    Scene._play_animations = native_play
    execution.install_scene_execution(g)
    return g


class ScenePhaseTests(unittest.TestCase):
    def setUp(self):
        self.g = phases_environment()

    def animation(self):
        return self.g.Animation(self.g.Mobject())

    def assert_released(self, scene, animation):
        self.assertFalse(animation.mobject._is_updating_suspended())
        self.assertFalse(animation.mobject._is_animating)
        self.assertNotIn(KEY, vars(scene))
        self.assertNotIn("_fmn_scene_execution", vars(scene))

    def test_stock_scene_keeps_native_path_and_direct_helpers(self):
        scene, animation = self.g.Scene(), self.animation()
        scene.play(animation)
        self.assertFalse(scene.used_phase_dispatch)
        self.assertEqual(scene.events, ["native-begin", "native-progress", "native-finish"])
        scene.events.clear()
        scene.begin_animations([animation])
        scene.progress_through_animations([animation])
        scene.finish_animations([animation])
        self.assertEqual(scene.events, ["direct-begin", "direct-progress", "direct-finish"])

    def test_cooperative_mro_has_reference_order_and_retains_public_identity(self):
        Base = self.g.Scene
        class First(Base):
            def begin_animations(self, animations):
                self.events.append("first-before")
                super().begin_animations(animations)
                self.events.append("first-after")

        class Authored(First):
            def begin_animations(self, animations):
                self.retained = animations
                self.events.append("begin-before")
                super().begin_animations(animations)
                self.events.append("begin-after")

            def progress_through_animations(self, animations):
                assert animations is self.retained
                assert animations[0].mobject._is_updating_suspended()
                self.events.append("progress-before")
                super().progress_through_animations(animations)
                self.events.append("progress-after")

            def finish_animations(self, animations):
                assert animations is self.retained
                self.events.append("finish-before")
                super().finish_animations(animations)
                self.events.append("finish-after")

        scene, animation = Authored(), self.animation()
        self.assertEqual(scene.play(animation), [.25])
        self.assertTrue(scene.used_phase_dispatch)
        self.assertEqual(scene.retained, [animation])
        self.assertIs(scene.retained[0], animation)
        self.assertEqual(scene.events, [
            "begin-before", "first-before", "native-begin", "first-after", "begin-after",
            "progress-before", "native-progress", "progress-after",
            "finish-before", "native-finish", "finish-after",
        ])
        self.assertEqual(animation.events.count("begin"), 1)
        self.assertEqual(animation.events.count("finish"), 1)
        self.assertEqual(scene.num_plays, 1)
        self.assert_released(scene, animation)

    def test_instance_and_live_base_replacements_dispatch_without_reinstall(self):
        Scene = self.g.Scene
        for mode in ("instance", "base"):
            with self.subTest(mode=mode):
                scene, animation = Scene(), self.animation()
                original = Scene.begin_animations
                def hook(self, animations):
                    self.seen = tuple(animations)
                    return original(self, animations)
                if mode == "instance":
                    scene.begin_animations = MethodType(hook, scene)
                else:
                    Scene.begin_animations = hook
                try:
                    scene.play(animation)
                    self.assertEqual(scene.seen, (animation,))
                    self.assertTrue(scene.used_phase_dispatch)
                finally:
                    Scene.begin_animations = original

    def test_hook_descriptor_is_resolved_only_at_its_phase(self):
        Base = self.g.Scene
        class Authored(Base):
            @property
            def progress_through_animations(self):
                self.events.append("get-progress")
                assert self.loop.state == "begun"
                return super().progress_through_animations
        scene = Authored()
        scene.play(self.animation())
        self.assertEqual(scene.events, ["native-begin", "get-progress", "native-progress", "native-finish"])

    def test_dynamic_attribute_override_selects_host_dispatch(self):
        Base = self.g.Scene
        class Authored(Base):
            def __getattribute__(self, name):
                value = super().__getattribute__(name)
                if name == "finish_animations":
                    def hook(animations):
                        self.events.append("dynamic-finish")
                        return value(animations)
                    return hook
                return value
        scene = Authored()
        scene.play(self.animation())
        self.assertEqual(scene.events, ["native-begin", "native-progress", "dynamic-finish", "native-finish"])

    def test_pre_play_can_install_a_phase_hook_and_builder_is_prepared_once(self):
        Base = self.g.Scene
        class Authored(Base):
            def pre_play(self):
                def begin(animations):
                    self.seen = tuple(animations)
                    return Base.begin_animations(self, animations)
                self.begin_animations = begin
        scene, animation = Authored(), self.animation()
        builder = self.g._AnimationBuilder(animation.mobject)
        calls = []
        def prepare(item):
            calls.append(item)
            return animation
        self.g.prepare_animation = prepare
        scene.play(builder)
        self.assertEqual(calls, [builder])
        self.assertEqual(scene.seen, (animation,))

    def test_missing_super_in_each_phase_is_refused_and_releases_transients(self):
        for name in ("begin_animations", "progress_through_animations", "finish_animations"):
            with self.subTest(phase=name):
                Scene = type("Missing", (self.g.Scene,), {name: lambda self, animations: None})
                scene, animation = Scene(), self.animation()
                with self.assertRaisesRegex(RuntimeError, "must call super"):
                    scene.play(animation)
                self.assertTrue(scene.loop.aborted)
                self.assertEqual(scene.num_plays, 0)
                self.assert_released(scene, animation)
                scene.wait(.25)
                self.assertEqual(scene.num_plays, 1)

    def test_duplicate_and_out_of_order_calls_do_not_repeat_native_work(self):
        for mode in ("duplicate", "progress", "finish"):
            Base = self.g.Scene
            class Invalid(Base):
                def begin_animations(self, animations):
                    super().begin_animations(animations)
                    if mode == "duplicate":
                        super().begin_animations(animations)
                    elif mode == "progress":
                        self.progress_through_animations(animations)
                    else:
                        self.finish_animations(animations)
            scene, animation = Invalid(), self.animation()
            with self.subTest(mode=mode), self.assertRaisesRegex(RuntimeError, "more than once|during Scene"):
                scene.play(animation)
            self.assertEqual(scene.events, ["native-begin"])
            self.assertEqual(animation.events.count("begin"), 1)
            self.assertNotIn("finish", animation.events)
            self.assert_released(scene, animation)

    def test_altered_animation_identity_is_rejected_before_native_begin(self):
        Base, other = self.g.Scene, self.animation()
        class Invalid(Base):
            def begin_animations(self, animations):
                super().begin_animations([other])
        scene, animation = Invalid(), self.animation()
        with self.assertRaisesRegex(ValueError, "identities and order"):
            scene.play(animation)
        self.assertEqual(scene.events, [])
        self.assertEqual(animation.events, [])
        self.assert_released(scene, animation)

    def test_hook_failure_before_or_after_each_phase_preserves_exception(self):
        Base = self.g.Scene
        for name in ("begin_animations", "progress_through_animations", "finish_animations"):
            for after in (False, True):
                failure = LookupError("authored phase")
                original = getattr(Base, name)
                def broken(self, animations):
                    if after:
                        original(self, animations)
                    raise failure
                Scene = type("Broken", (Base,), {name: broken})
                scene, animation = Scene(), self.animation()
                with self.subTest(phase=name, after=after), self.assertRaises(LookupError) as caught:
                    scene.play(animation)
                self.assertIs(caught.exception, failure)
                self.assertTrue(scene.loop.aborted)
                self.assertEqual(scene.num_plays, 0)
                self.assert_released(scene, animation)

    def test_native_failure_cannot_be_swallowed_and_continue_to_next_phase(self):
        Base = self.g.Scene
        class Swallows(Base):
            def begin_animations(self, animations):
                try:
                    super().begin_animations(animations)
                except LookupError:
                    pass
        scene, animation = Swallows(), self.animation()
        animation.fail = "begin"
        with self.assertRaises(LookupError) as caught:
            scene.play(animation)
        self.assertIs(caught.exception, animation.error)
        self.assertEqual(scene.events, ["native-begin"])
        self.assert_released(scene, animation)

    def test_reentrant_play_is_refused_and_next_independent_play_works(self):
        Base, other = self.g.Scene, self.animation()
        class Reenters(Base):
            def progress_through_animations(self, animations):
                self.play(other)
                super().progress_through_animations(animations)
        scene, animation = Reenters(), self.animation()
        with self.assertRaisesRegex(RuntimeError, "another play/wait"):
            scene.play(animation)
        self.assert_released(scene, animation)
        scene.progress_through_animations = MethodType(Base.progress_through_animations, scene)
        scene.play(animation)
        self.assertEqual(scene.num_plays, 1)

    def test_wait_empty_play_and_pre_post_do_not_require_phase_delegation(self):
        Base = self.g.Scene
        class Authored(Base):
            def begin_animations(self, animations):
                raise AssertionError("no animation phase expected")
            def pre_play(self):
                self.events.append("pre")
            def post_play(self):
                self.events.append("post")
        scene = Authored()
        scene.wait(.25)
        scene.play()
        self.assertEqual(scene.events, ["pre", ("wait", .25), "post"])
        self.assertNotIn(KEY, vars(scene))

    def test_prepared_timing_rates_and_options_cannot_change_in_begin_hook(self):
        values = {
            "run_time": 2.0, "run_time_frames": 43, "rate_func": lambda alpha: alpha,
            "lag_ratio": .4, "time_span": (0., 2.), "remover": True,
            "suspend_mobject_updating": False, "final_alpha_value": .5,
            "mobject": self.g.Mobject(), "target_mobject": self.g.Mobject(),
        }
        Base = self.g.Scene
        for name, value in values.items():
            with self.subTest(option=name):
                class Changes(Base):
                    def begin_animations(self, animations):
                        setattr(animations[0], name, value)
                        super().begin_animations(animations)
                scene, animation = Changes(), self.animation()
                with self.assertRaisesRegex(RuntimeError, "prepared animation configuration.*pre_play"):
                    scene.play(animation)
                self.assertEqual(scene.events, [])
                self.assert_released(scene, animation)

    def test_nested_frame_counts_and_member_order_cannot_change_after_preparation(self):
        Base = self.g.Scene
        for mode in ("frames", "rate", "remover", "order", "replacement"):
            with self.subTest(mode=mode):
                first, second = self.animation(), self.animation()
                group = self.g.AnimationGroup(first, second)
                first.run_time_frames = 3
                class Changes(Base):
                    def begin_animations(self, animations):
                        root = animations[0]
                        if mode == "frames":
                            first.run_time_frames = 7
                        elif mode == "rate":
                            first.rate_func = lambda alpha: alpha * alpha
                        elif mode == "remover":
                            first.remover = True
                        elif mode == "order":
                            root.animations = tuple(reversed(root.animations))
                        else:
                            root.animations = (first, first)
                        super().begin_animations(animations)
                scene = Changes()
                with self.assertRaisesRegex(RuntimeError, "prepared animation configuration"):
                    scene.play(group)
                self.assertEqual(scene.events, [])
                self.assert_released(scene, group)

    def test_config_edits_before_and_after_every_phase_are_refused(self):
        Base = self.g.Scene
        for name in ("begin_animations", "progress_through_animations", "finish_animations"):
            for after in (False, True):
                original = getattr(Base, name)
                def changes(self, animations):
                    if after:
                        original(self, animations)
                    animations[0].run_time_frames = 5
                    if not after:
                        original(self, animations)
                Scene = type("Changes", (Base,), {name: changes})
                scene, animation = Scene(), self.animation()
                animation.run_time_frames = 3
                with self.subTest(phase=name, after=after), self.assertRaisesRegex(
                    RuntimeError, "prepared animation configuration"
                ):
                    scene.play(animation)
                self.assertEqual(scene.num_plays, 0)
                self.assert_released(scene, animation)

    def test_native_parameter_vectors_and_authored_lowering_options_are_snapshotted(self):
        Base, Animation = self.g.Scene, self.g.Animation
        class Native(Animation):
            def __init__(self, mob):
                super().__init__(mob)
                self.axis = np.array([0., 0., 1.])
                self.coefficient = 2.
            def _native_params(self):
                return {"axis": self.axis, "amount": self.coefficient}
        for mode in ("in-place", "scalar"):
            class Changes(Base):
                def begin_animations(self, animations):
                    if mode == "in-place":
                        animations[0].axis[0] = 1.
                    else:
                        animations[0].coefficient = 3.
                    super().begin_animations(animations)
            scene, animation = Changes(), Native(self.g.Mobject())
            with self.subTest(mode=mode), self.assertRaisesRegex(RuntimeError, "configuration"):
                scene.play(animation)
            self.assertEqual(scene.events, [])
            self.assert_released(scene, animation)

    def test_scene_mobject_and_authored_metadata_remain_editable(self):
        Base = self.g.Scene
        class Edits(Base):
            def begin_animations(self, animations):
                self.description = "authored scene state"
                animations[0].mobject.color = "blue"
                animations[0].author_notes.append("begin")
                super().begin_animations(animations)
            def progress_through_animations(self, animations):
                animations[0].mobject.position = [1., 2., 0.]
                super().progress_through_animations(animations)
                animations[0].author_notes.append("progressed")
            def finish_animations(self, animations):
                super().finish_animations(animations)
                animations[0].mobject.color = "green"
        scene, animation = Edits(), self.animation()
        animation.author_notes = []
        scene.play(animation)
        self.assertEqual(animation.author_notes, ["begin", "progressed"])
        self.assertEqual(animation.mobject.color, "green")
        self.assertEqual(animation.mobject.position, [1., 2., 0.])
        self.assertEqual(scene.num_plays, 1)
        self.assert_released(scene, animation)

    def test_native_default_lifecycle_can_derive_config_without_a_false_refusal(self):
        Base, Animation = self.g.Scene, self.g.Animation
        class Derives(Animation):
            def begin(self):
                self.run_time = 2.
                self.target_mobject = self.mobject
                super().begin()
            def finish(self):
                super().finish()
                self.run_time_frames = None
        class Hooks(Base):
            def begin_animations(self, animations):
                super().begin_animations(animations)
            def progress_through_animations(self, animations):
                super().progress_through_animations(animations)
            def finish_animations(self, animations):
                super().finish_animations(animations)
        scene, animation = Hooks(), Derives(self.g.Mobject())
        scene.play(animation)
        self.assertEqual(scene.num_plays, 1)
        self.assert_released(scene, animation)

    def test_pre_play_remains_the_supported_configuration_boundary(self):
        Base = self.g.Scene
        class Configures(Base):
            def pre_play(self):
                self.animation.run_time_frames = 43
                self.animation.rate_func = self.rate
            def begin_animations(self, animations):
                assert animations[0].run_time_frames == 43
                assert animations[0].rate_func is self.rate
                super().begin_animations(animations)
        scene, animation = Configures(), self.animation()
        scene.animation = animation
        scene.rate = lambda alpha: alpha
        scene.play(animation)
        self.assertEqual(scene.num_plays, 1)
        self.assert_released(scene, animation)

    def test_configuration_snapshots_do_not_invoke_authored_getters(self):
        Base, Animation = self.g.Scene, self.g.Animation
        class Authored(Animation):
            @property
            def path_func(self):
                raise AssertionError("configuration admission invoked an authored getter")
        class Hooked(Base):
            def begin_animations(self, animations):
                super().begin_animations(animations)
        scene, animation = Hooked(), Authored(self.g.Mobject())
        scene.play(animation)
        self.assertEqual(scene.num_plays, 1)
        self.assert_released(scene, animation)

    def test_terminal_hook_cannot_drop_a_duplicate_prepared_root(self):
        Base = self.g.Scene
        class Changes(Base):
            def finish_animations(self, animations):
                super().finish_animations(animations)
                animations.pop()
        scene, animation = Changes(), self.animation()
        with self.assertRaisesRegex(RuntimeError, "prepared animation configuration"):
            scene.play(animation, animation)
        self.assertEqual(scene.num_plays, 0)
        self.assert_released(scene, animation)

    def test_terminal_callback_cannot_mutate_the_hook_retained_animation_list(self):
        Base, Animation = self.g.Scene, self.g.Animation
        class Retains(Base):
            def finish_animations(self, animations):
                self.retained_animations = animations
                super().finish_animations(animations)
                return animations
        class RemovesRoot(Animation):
            def clean_up_from_scene(self, scene):
                super().clean_up_from_scene(scene)
                scene.retained_animations.pop()
        scene, animation = Retains(), RemovesRoot(self.g.Mobject())
        with self.assertRaisesRegex(RuntimeError, "prepared animation membership"):
            scene.play(animation)
        self.assertEqual(animation.events.count("begin"), 1)
        self.assertEqual(animation.events.count("finish"), 1)
        self.assertEqual(animation.events.count("cleanup"), 1)
        self.assertEqual(scene.loop.state, "finished")
        self.assertTrue(scene.loop.aborted)
        self.assertEqual(scene.retained_animations, [])
        self.assertEqual(scene.num_plays, 0)
        self.assert_released(scene, animation)

    def test_descriptor_backed_native_option_changes_are_refused_without_getters(self):
        Base, Animation = self.g.Scene, self.g.Animation
        calls = []
        class Native(Animation):
            def __init__(self, mob):
                super().__init__(mob)
                self._coefficient = 2.
            @property
            def coefficient(self):
                calls.append("getter")
                return self._coefficient
            def _native_params(self):
                return {"amount": self.coefficient}
        class Changes(Base):
            def begin_animations(self, animations):
                animations[0]._coefficient = 3.
                super().begin_animations(animations)
        scene, animation = Changes(), Native(self.g.Mobject())
        with self.assertRaisesRegex(RuntimeError, "prepared animation configuration"):
            scene.play(animation)
        self.assertEqual(calls, [])
        self.assertEqual(scene.events, [])
        self.assert_released(scene, animation)

    def test_private_clock_slot_is_hidden_before_after_super_scene_code(self):
        Base, Animation = self.g.Scene, self.g.Animation
        class Clock(Animation):
            def begin(self):
                super().begin()
                # The explicit loop fixture models admission of a private
                # native timing slot after its public children have begun.
                self.scene.slot_visible = True
            def hide_slot(self):
                self.scene.slot_visible = False
        self.g._fmn_camera_clock_driver_type = Clock
        class Hooks(Base):
            def begin_animations(self, animations):
                super().begin_animations(animations)
                assert not self.slot_visible
            def progress_through_animations(self, animations):
                assert not self.slot_visible
                super().progress_through_animations(animations)
        scene, animation = Hooks(), Clock(self.g.Mobject())
        animation.scene = scene
        animation.animations = ()
        scene.slot_visible = False
        scene.play(animation)
        self.assertFalse(scene.slot_visible)
        self.assertEqual(scene.num_plays, 1)
        self.assert_released(scene, animation)


if __name__ == "__main__":
    unittest.main()
