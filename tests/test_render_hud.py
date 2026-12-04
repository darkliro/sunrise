"""tools/render_hud_mega.py and tools/render_vanilla_capture.py: their offline proofs (no game, no display)."""

import io
import os
import tempfile
import time
import unittest
from pathlib import Path

from tools import render_hud_mega, render_vanilla_capture, test_render_hud_parity
from tools.test_frame_identity_parity import write_png


class ComparerTests(unittest.TestCase):
    def test_exact_comparison_and_a_24_step_shift(self):
        with tempfile.TemporaryDirectory() as folder:
            self.assertEqual(test_render_hud_parity.comparison_problems(Path(folder), (64, 48)), [])

    def test_scene_selection_refuses_unknown_duplicate_empty_and_zero(self):
        self.assertEqual(test_render_hud_parity.scene_problems(), [])

    def test_empty_and_truncated_frames_are_refused(self):
        with tempfile.TemporaryDirectory() as folder:
            self.assertEqual(test_render_hud_parity.frame_problems(Path(folder)), [])

    def test_the_default_run_cannot_skip_a_scene(self):
        self.assertEqual(test_render_hud_parity.scene_problems(), [])

    def test_the_desktop_display_is_refused(self):
        self.assertEqual(test_render_hud_parity.isolation_problems(), [])


class FakeCtl:
    """A control socket that answers with `handler(line)` and records the lines it was sent."""

    def __init__(self, handler):
        self.handler = handler
        self.lines = []

    def __call__(self, line, timeout=300):
        self.lines.append(line)
        return self.handler(line)


def fake_session(handler):
    session = object.__new__(render_hud_mega.Session)
    session.label = 'fake'
    session.ctl = FakeCtl(handler)
    return session


def blank_png(path, width=854, height=480):
    write_png(path, width, height, [bytes(width * 3)] * height)


class DriverTests(unittest.TestCase):
    def test_a_game_command_that_failed_is_not_a_success(self):
        session = fake_session(lambda line: {'ok': True, 'success': False, 'chat': [], 'result': None})
        with self.assertRaisesRegex(RuntimeError, 'did not succeed'):
            session.run('gamerule advance_time false')
        session = fake_session(lambda line: {'ok': True, 'success': True, 'chat': [], 'result': 1})
        self.assertEqual(session.run('gamerule advance_time false')['result'], 1)

    def test_a_control_error_is_not_a_success(self):
        session = fake_session(lambda line: {'error': 'no world open', 'kind': 'state'})
        with self.assertRaisesRegex(RuntimeError, 'no world open'):
            session.checked('key esc tap')

    def test_a_scene_time_already_set_is_read_back_and_not_set_again(self):
        session = fake_session(lambda line: {'ok': True, 'success': True, 'chat': [], 'result': 6000})
        session.set_scene_time('overworld', 6000)
        self.assertEqual(session.ctl.lines, ['command execute in minecraft:overworld run time query time'])
        session = fake_session(lambda line: {'ok': True, 'success': True, 'chat': [], 'result': 1000})
        session.set_scene_time('overworld', 6000)
        self.assertEqual(session.ctl.lines, ['command execute in minecraft:overworld run time query time',
                                             'command execute in minecraft:overworld run time set 6000'])

    def test_the_inventory_scene_expects_the_creative_screen(self):
        where, day_time, (x, y, z), yaw, pitch, ui, weather = render_hud_mega.SCENES['inventory']
        self.assertEqual(render_hud_mega.SCREENS[ui], 'creative')
        status = {'dimension': f'minecraft:{where}', 'player': {'position': [x, y, z]},
                  'yaw': float(yaw), 'pitch': float(pitch), 'day_time': day_time, 'screen': 'creative'}
        fake_session(lambda line: status).verify_scene(
            'inventory', {'rain_level': [0.0, 0.0], 'rain': 0.0, 'thunder': 0.0, 'thunder_level': [0.0, 0.0]})

    def test_a_screenshot_is_new_and_its_size_is_checked(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'shot.png'
            path.write_bytes(b'old')
            seen = {}

            def shoot(line):
                seen['old file removed'] = not path.exists()
                blank_png(path)
                return {'ok': True, 'width': 854, 'height': 480}

            session = fake_session(shoot)
            session.screenshot(path)
            self.assertTrue(seen['old file removed'], 'the stale capture was still there when the shot was asked for')

            stale = Path(folder) / 'stale.png'

            def shoot_stale(line):
                blank_png(stale)
                os.utime(stale, (time.time() - 3600, time.time() - 3600))
                return {'ok': True, 'width': 854, 'height': 480}

            with self.assertRaisesRegex(RuntimeError, 'predates'):
                fake_session(shoot_stale).screenshot(stale)
            with self.assertRaisesRegex(RuntimeError, 'the window is'):
                fake_session(lambda line: {'ok': True, 'width': 640, 'height': 480}).screenshot(Path(folder) / 'x.png')
            with self.assertRaisesRegex(RuntimeError, 'no renderer'):
                fake_session(lambda line: {'error': 'no renderer yet'}).screenshot(Path(folder) / 'y.png')

    def test_the_final_scene_state_is_read_back(self):
        where, day_time, (x, y, z), yaw, pitch, ui, weather = render_hud_mega.SCENES['day_water']
        status = {'dimension': f'minecraft:{where}', 'player': {'position': [x, y, z]},
                  'yaw': float(yaw), 'pitch': float(pitch), 'day_time': day_time,
                  'screen': render_hud_mega.SCREENS[ui]}
        snap = {'rain_level': [0.0, 0.0], 'rain': 0.0, 'thunder': 0.0, 'thunder_level': [0.0, 0.0]}
        session = fake_session(lambda line: status)
        self.assertEqual(session.verify_scene('day_water', snap), status)
        for key, value, word in (('dimension', 'minecraft:the_end', 'dimension'),
                                 ('day_time', 18000, 'time'), ('screen', 'paused', 'screen'),
                                 ('yaw', 90.0, 'yaw'), ('pitch', -10.0, 'pitch')):
            wrong = dict(status, **{key: value})
            with self.assertRaisesRegex(RuntimeError, word):
                fake_session(lambda line: wrong).verify_scene('day_water', snap)
        with self.assertRaisesRegex(RuntimeError, 'rain levels'):
            fake_session(lambda line: status).verify_scene('day_water', {'rain_level': [1.0, 1.0]})
        with self.assertRaisesRegex(RuntimeError, 'thunder levels'):
            fake_session(lambda line: status).verify_scene(
                'day_water', dict(snap, thunder_level=[1.0, 1.0]))

    def test_close_reaps_a_client_whose_quit_reply_is_not_json(self):
        class BadCtl:
            def __call__(self, line, timeout=300):
                raise ValueError('Expecting value')
            def close(self):
                pass

        class Process:
            def __init__(self):
                self.waits, self.kills = 0, 0
            def wait(self, timeout=None):
                self.waits += 1
                return 0
            def kill(self):
                self.kills += 1

        with tempfile.TemporaryDirectory() as folder:
            session = object.__new__(render_hud_mega.Session)
            session.ctl, session.process = BadCtl(), Process()
            session.log = io.StringIO()
            session.socket_dir = Path(folder) / 'socket-dir'
            session.socket_dir.mkdir()
            session.close()
            self.assertFalse(session.socket_dir.exists())
            self.assertEqual(session.process.waits, 1)
            self.assertTrue(session.log.closed)


class CaptureTests(unittest.TestCase):
    def test_x11_decode_uses_the_images_depth_byte_order_and_masks(self):
        self.assertEqual(test_render_hud_parity.decode_problems(), [])

    def test_output_path_is_allocated_and_never_a_symbolic_link(self):
        self.assertEqual(test_render_hud_parity.output_problems(), [])

    def test_write_png_is_atomic_and_readable(self):
        with tempfile.TemporaryDirectory() as folder:
            out = render_vanilla_capture.write_png(Path(folder) / 'shot.png', bytes((1, 2, 3)) * 4, 2, 2)
            self.assertEqual(out.read_bytes()[:8], b'\x89PNG\r\n\x1a\n')
            self.assertEqual(sorted(path.name for path in Path(folder).iterdir()), ['shot.png'])


if __name__ == '__main__':
    unittest.main()
