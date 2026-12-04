#!/usr/bin/env python3
"""Boot the client once per scene set on one private Xvfb and compare every capture exactly."""
from __future__ import annotations

import argparse
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import lab, png_exact  # noqa: E402
from tools.render_vanilla_capture import CaptureError, PrivateDisplay, reap  # noqa: E402
from tools.test_frame_identity_parity import compare  # noqa: E402

RUN = ROOT / '.local' / 'render-hud'
# 🤖 Agent: `cargo build --profile fast -p sunrise-game --bin sunrise-client` puts it here; `--binary` picks another.
BINARY = Path(os.environ.get('SUNRISE_CLIENT_BIN', lab.cargo_target() / 'fast' / 'sunrise-client'))
SIZE = (854, 480)
# 🤖 Agent: One boot may take this long from spawn to the first ready frame; every startup call is cut to it.
BOOT_SECONDS = 240
SEED = '7'
X, Y, Z = 8, 160, 8

# 🤖 Agent: Every camera stands on a block this tool built, so no scene is falling, floating or swimming while drawn.
VIEW = (X + .5, Y, Z - 6.5)          # on the platform, north of the pool, facing it
GLASS = (X - 19.5, Y, Z + 4.5)      # on the stained-glass floor, facing the wall
MOBS = (X - 23.5, Y, Z - 27.5)       # on the mob platform, facing the frozen entities
# 🤖 Agent: name -> (dimension, time, (x, y, z), yaw, pitch, ui, weather).
SCENES = {
    'day_water': ('overworld', 6000, VIEW, 0, 20, (), 'clear'),
    'night_lights': ('overworld', 18000, VIEW, 180, 0, (), 'clear'),
    'glass': ('overworld', 6000, GLASS, 180, 0, (), 'clear'),
    'entities': ('overworld', 6000, MOBS, 0, 5, (), 'clear'),
    'hud_sun': ('overworld', 4000, VIEW, -70, -85, ('chat',), 'clear'),
    'rain_day': ('overworld', 6000, VIEW, 0, 10, (), 'rain'),
    'night_sky': ('overworld', 18000, VIEW, 30, -55, (), 'clear'),
    'menu': ('overworld', 18000, VIEW, 180, 45, ('pause',), 'clear'),
    'inventory': ('overworld', 6000, VIEW, 0, 10, ('creative',), 'clear'),
    'chat_screen': ('overworld', 6000, VIEW, 0, 10, ('chat_screen',), 'clear'),
    'end_sky': ('the_end', 6000, (1000.5, 100, 1000.5), 0, -50, (), 'clear'),
    'options': ('overworld', 6000, VIEW, 0, 10, ('options',), 'clear'),
}
# 🤖 Agent: The screen a scene's ui leaves open, as `status` names it; the creative world's inventory is `creative`.
SCREENS = {(): 'playing', ('chat',): 'playing', ('pause',): 'paused', ('creative',): 'creative',
           ('chat_screen',): 'chat', ('options',): 'options'}
# 🤖 Agent: weather -> (rain, thunder), the levels the frame reaches after the scene's weather command.
WEATHER = {'clear': (0.0, 0.0), 'rain': (1.0, 0.0)}


class Deadline:
    """The time a boot has left: every blocking startup call is cut to it instead of its own 180-300s."""

    def __init__(self, seconds: float):
        self.end = time.monotonic() + seconds

    def remaining(self) -> float:
        return self.end - time.monotonic()

    def timeout(self, wanted: float) -> float:
        """`wanted` seconds, cut to what is left; asking after the deadline fails instead of overshooting it."""
        left = self.remaining()
        if left <= 0:
            raise RuntimeError(f'boot deadline passed before a {wanted:g}s call could start')
        return min(wanted, left)


class Ctl:
    """The control socket: one line in, one JSON reply out, with the whole call bounded by `timeout`."""

    def __init__(self, socket_path: Path, timeout: float):
        self.socket = socket.socket(socket.AF_UNIX)
        self.file = None
        try:
            self.socket.settimeout(timeout)
            self.socket.connect(str(socket_path))
            self.file = self.socket.makefile('rwb', buffering=0)
        except BaseException:
            self.socket.close()
            raise

    def __call__(self, line: str, timeout: float = 300):
        # 🤖 Agent: The deadline covers send and every read: a reply trickling in cannot reset the wait per chunk.
        end = time.monotonic() + timeout
        self.socket.settimeout(timeout)
        self.file.write((line + '\n').encode())
        data = b''
        while not data.endswith(b'\n'):
            self.socket.settimeout(max(0.001, end - time.monotonic()))
            chunk = self.socket.recv(65536)
            if not chunk:
                raise RuntimeError(f'control socket closed during {line!r}')
            data += chunk
        reply = json.loads(data)
        if not isinstance(reply, dict):
            raise RuntimeError(f'control socket reply is not an object: {reply!r}')
        return reply

    def close(self):
        try:
            if self.file is not None:
                self.file.close()
        except OSError:
            pass
        finally:
            self.file = None
        try:
            self.socket.close()
        except OSError:
            pass


def session_env(display: PrivateDisplay, run_dir: Path, label: str):
    """The game folder and environment of one boot: its own homes under the run, and this run's display only."""
    folder = run_dir / 'games' / label
    home = run_dir / 'home' / label
    # 🤖 Agent: Each boot gets its own game, launcher and XDG folders, so parallel runs cannot share caller state.
    homes = {key: home / name for key, name in (
        ('SUNRISE_HOME', 'game'), ('SUNRISE_LAUNCHER_HOME', 'launcher'),
        ('XDG_DATA_HOME', 'data'), ('XDG_CONFIG_HOME', 'config'),
        ('XDG_CACHE_HOME', 'cache'), ('XDG_STATE_HOME', 'state'))}
    for path in homes.values():
        path.mkdir(parents=True, exist_ok=True)
    env = lab.game_env(SUNRISE_STILL='1', **{key: str(path) for key, path in homes.items()})
    env['DISPLAY'] = display.name
    # 🤖 Agent: Only this run's cookie opens its Xvfb; the caller's Wayland socket is not reachable.
    env['XAUTHORITY'] = str(display.auth)
    for key in ('WAYLAND_DISPLAY', 'WAYLAND_SOCKET'):
        env.pop(key, None)
    return folder, env


class Session:
    """One game boot in its own game folder, homes and log, driven by the control socket."""

    def __init__(self, label: str, display: PrivateDisplay, run_dir: Path):
        self.label = label
        self.log_path = None
        self.socket_dir = None
        self.log = None
        self.ctl = None
        self.process = None
        self.boot = Deadline(BOOT_SECONDS)
        try:
            self.folder, env = session_env(display, run_dir, label)
            self.log_path = self.folder / 'client.log'
            shutil.rmtree(self.folder, ignore_errors=True)
            self.folder.mkdir(parents=True)
            (self.folder / 'options.txt').write_text(
                'chatVisibility:2\ntutorialStep:none\npauseOnLostFocus:false\nrenderClouds:false\nvignette:false\n')
            # 🤖 Agent: The socket lives in a private short-path folder that close() removes, as the game needs short paths.
            self.socket_dir = Path(tempfile.mkdtemp(prefix='hud-ctl-'))
            self.socket = self.socket_dir / 'control.sock'
            self.log = self.log_path.open('w')
            self.process = subprocess.Popen(
                [str(BINARY), '--resources', str(lab.RESOURCES), '--world', 'hud', '--seed', SEED,
                 '--creative', '--name', 'Frames',
                 '--control-socket', str(self.socket), '--game-dir', str(self.folder),
                 '--width', str(SIZE[0]), '--height', str(SIZE[1]), '--render-distance', '6'],
                cwd=self.folder, env=env, stdout=self.log, stderr=subprocess.STDOUT, text=True)
        except BaseException:
            self.close()
            raise
        self.started = time.monotonic()

    def connect(self, timeout: float = BOOT_SECONDS):
        """Wait for the control socket and the world behind it, inside `timeout` seconds of startup."""
        self.boot = Deadline(timeout)
        while True:
            if self.process.poll() is not None:
                tail = self.log_path.read_text(errors='replace')[-1500:]
                raise RuntimeError(f'{self.label}: client exited: {tail}')
            if self.socket.exists():
                try:
                    self.ctl = Ctl(self.socket, self.boot.timeout(30))
                    self.ensure_world()
                    return
                except OSError:
                    if self.ctl is not None:
                        self.ctl.close()
                    self.ctl = None
            if self.boot.remaining() <= 0:
                raise RuntimeError(f'{self.label}: no control socket after {timeout}s')
            time.sleep(min(0.3, self.boot.remaining()))

    def ensure_world(self):
        """Wait for the world under the boot screen, then open the creative world, inside the boot budget."""
        status = {}
        for _ in range(40):
            status = self.checked('status', self.boot.timeout(60))
            if status.get('chunks', 0) > 0:
                self.wait_ready(self.boot)
                return
            if status.get('pause_menu'):
                self.checked('close')
            self.wait_ticks(20, self.boot)
        self.checked('open hud 7 creative', self.boot.timeout(180))
        for _ in range(600):
            status = self.checked('status', self.boot.timeout(60))
            if status.get('chunks', 0) > 0:
                self.wait_ready(self.boot)
                return
            self.wait_ticks(20, self.boot)
        raise RuntimeError(f'{self.label}: world never loaded: {status.get("chunks")} chunks')

    def wait_ready(self, deadline: Deadline | None = None, timeout: float = 300):
        """Until the shot's gates hold on two ticks running: nothing pending, no dirty light, a drawn frame between."""
        end = time.monotonic() + timeout
        if deadline is not None:
            end = min(end, time.monotonic() + max(0.0, deadline.remaining()))
        previous = None
        while time.monotonic() < end:
            status = self.checked('status', deadline.timeout(60) if deadline is not None else 60)
            ready = (status.get('player') is not None
                     and status.get('chunks', 0) > 0
                     and status.get('pending_chunks') == 0
                     and status.get('dirty_light') == 0
                     and (status.get('server') or {}).get('loaded') is not False)
            # 🤖 Agent: A second clean poll after a drawn frame also covers the section and light work a first poll missed.
            if ready and previous is not None and previous['ready'] \
                    and int(status.get('frames') or 0) > previous['frames']:
                return status
            previous = {'ready': ready, 'frames': int(status.get('frames') or 0)}
            self.wait_ticks(2, deadline)
        raise RuntimeError(f'{self.label}: not ready after {timeout}s')

    def checked(self, line, timeout=120):
        """A control command whose reply must carry no error (a UI wait, an option, a key, a screen)."""
        reply = self.ctl(line, timeout)
        if reply.get('error'):
            raise RuntimeError(f'{self.label}: {line}: {reply}')
        return reply

    def run(self, command, timeout=120):
        """A game command: retried while its chunks load, failed when the game answers success false."""
        reply = None
        for _ in range(40):
            reply = self.ctl('command ' + command, timeout)
            if 'not loaded' in json.dumps(reply):
                self.wait_ticks(10)
                continue
            break
        if reply.get('error'):
            raise RuntimeError(f'{self.label}: /{command}: {reply}')
        if reply.get('success') is not True:
            raise RuntimeError(f'{self.label}: /{command} did not succeed: {json.dumps(reply)[:1000]}')
        return reply

    def set_scene_time(self, where: str, day_time: int):
        """Set the dimension's clock to the scene's time, unless a readback says it is already there."""
        current = self.run(f'execute in minecraft:{where} run time query time').get('result')
        if current != day_time:
            self.run(f'execute in minecraft:{where} run time set {day_time}')

    def wait_ticks(self, ticks=30, deadline: Deadline | None = None):
        """Advance `ticks` game ticks, cut to `deadline` when the boot is still inside one."""
        self.checked(f'wait {ticks}', deadline.timeout(120) if deadline is not None else 300)

    def screenshot(self, path: Path):
        """Take the shot, then require the reply's size, the file's existence, its mtime and a strict PNG frame."""
        path = Path(path)
        path.unlink(missing_ok=True)
        requested = time.time()
        reply = self.ctl('screenshot ' + str(path), 180)
        if reply.get('error') or not reply.get('ok'):
            raise RuntimeError(f'{self.label}: screenshot {path}: {reply}')
        if (reply.get('width'), reply.get('height')) != SIZE:
            raise RuntimeError(f'{self.label}: screenshot {path} is {reply.get("width")}x'
                               f'{reply.get("height")}, the window is {SIZE[0]}x{SIZE[1]}')
        if not path.is_file():
            raise RuntimeError(f'{self.label}: screenshot {path} was not written')
        stat = path.stat()
        if stat.st_size == 0:
            raise RuntimeError(f'{self.label}: screenshot {path} is empty')
        # 🤖 Agent: The file was removed before the request, so an older PNG at this path can never pass as this shot.
        if stat.st_mtime_ns < int((requested - 2) * 1e9):
            raise RuntimeError(f'{self.label}: screenshot {path} predates the request: mtime {stat.st_mtime_ns}')
        problem = frame_problem(path)
        if problem:
            raise RuntimeError(f'{self.label}: screenshot {problem}')
        return reply

    def clocks(self):
        """The frame clocks as they stand; #7989 pins them inside a capture, not in a bare command."""
        reply = self.checked('render-clocks', 120)
        if os.environ.get('RENDER_HUD_CLOCKS'):
            status = self.checked('status', 60)
            print('clocks', self.label, json.dumps({
                'dimension': status.get('dimension'),
                'screen': status.get('screen'),
                'day_time': reply.get('day_time'),
                'end_clock': reply.get('end_clock'),
                'frame_ticks': reply.get('frame_ticks'),
                'sky_darken': reply.get('sky_darken'),
                'rain': reply.get('rain'),
                'rain_level': reply.get('rain_level'),
                'thunder': reply.get('thunder'),
                'thunder_level': reply.get('thunder_level'),
                'remote_clocks': reply.get('remote_clocks'),
            }), flush=True)
        return reply

    def verify_scene(self, scene: str, clocks):
        """The scene the game reports before its shot: camera, dimension, time, weather and open screen."""
        where, day_time, (x, y, z), yaw, pitch, ui, weather = SCENES[scene]
        status = self.checked('status', 60)
        problems = []
        if status.get('dimension') != f'minecraft:{where}':
            problems.append(f'dimension {status.get("dimension")}, scene asks for minecraft:{where}')
        player = status.get('player') or {}
        position = player.get('position')
        if not (isinstance(position, list) and len(position) == 3
                and all(isinstance(v, (int, float)) and abs(v - want) <= 1e-6
                        for v, want in zip(position, (x, y, z)))):
            problems.append(f'position {position}, scene asks for {[x, y, z]}')
        if not (isinstance(status.get('yaw'), (int, float))
                and abs((status.get('yaw') - yaw + 180) % 360 - 180) <= 1e-3):
            problems.append(f'yaw {status.get("yaw")}, scene asks for {yaw}')
        if status.get('pitch') != float(pitch):
            problems.append(f'pitch {status.get("pitch")}, scene asks for {pitch}')
        if status.get('day_time') != day_time:
            problems.append(f'time {status.get("day_time")}, scene asks for {day_time}')
        if status.get('screen') != SCREENS[ui]:
            problems.append(f'screen {status.get("screen")}, scene asks for {SCREENS[ui]}')
        rain_target, thunder_target = WEATHER[weather]
        if clocks.get('rain') != rain_target:
            problems.append(f'rain level {clocks.get("rain")}, scene asks for {rain_target}')
        if clocks.get('rain_level') != [rain_target, rain_target]:
            problems.append(f'rain levels {clocks.get("rain_level")}, scene asks for [{rain_target}, {rain_target}]')
        if clocks.get('thunder') != thunder_target:
            problems.append(f'thunder level {clocks.get("thunder")}, scene asks for {thunder_target}')
        if clocks.get('thunder_level') != [thunder_target, thunder_target]:
            problems.append(f'thunder levels {clocks.get("thunder_level")}, '
                            f'scene asks for [{thunder_target}, {thunder_target}]')
        if problems:
            raise RuntimeError(f'{self.label}: {scene} is not the scene it claims: ' + '; '.join(problems))
        return status

    def close(self):
        """Reap the client and remove its socket folder, whatever the shutdown reply was or interrupts it."""
        asked = False
        try:
            if self.ctl is not None:
                try:
                    self.ctl('quit', 120)
                    asked = True
                except BaseException:
                    pass
                try:
                    self.ctl.close()
                except BaseException:
                    pass
                self.ctl = None
        finally:
            try:
                if self.process is not None:
                    # 🤖 Agent: Without a working socket there is nothing to wait for, so an interrupt cannot stall here.
                    if not asked:
                        self.process.kill()
                    reap(self.process, 60 if asked else 5)
            finally:
                try:
                    if self.log is not None:
                        self.log.close()
                finally:
                    if self.socket_dir is not None:
                        shutil.rmtree(self.socket_dir, ignore_errors=True)
                        self.socket_dir = None


def resolve_scenes(raw, sample: int | None):
    """The sampled scene names, or a ValueError naming what is unknown, duplicated or empty."""
    names = list(SCENES) if raw is None else [name.strip() for name in raw.split(',')]
    if not names or any(not name for name in names):
        raise ValueError('--scenes names no scene')
    duplicates = sorted({name for name in names if names.count(name) > 1})
    if duplicates:
        raise ValueError(f'duplicate scenes: {", ".join(duplicates)}')
    unknown = [name for name in names if name not in SCENES]
    if unknown:
        raise ValueError(f'unknown scenes: {", ".join(unknown)} (known: {", ".join(SCENES)})')
    if sample is None:
        sample = len(names)
    if sample < 1:
        raise ValueError(f'--sample {sample}: at least one scene is needed')
    if sample > len(names):
        raise ValueError(f'--sample {sample} of {len(names)} selected scenes')
    stride = max(1, len(names) // sample)
    return names[::stride][:sample]


def prepare(session: Session):
    session.checked('close')
    session.checked('resume')
    session.checked('options-set pauseOnLostFocus false')
    for rule in ('send_command_feedback false', 'advance_time false', 'advance_weather false',
                 'spawn_mobs false', 'random_tick_speed 0'):
        session.run('gamerule ' + rule)
    session.run('weather clear 1000000')
    session.run(f'forceload add {X-48} {Z-48} {X+48} {Z+48}')
    session.run('execute in minecraft:the_end run forceload add 984 984 1016 1016')
    # 🤖 Agent: An End island to stand on, built the same in every boot.
    session.run('execute in minecraft:the_end run fill 990 99 990 1010 99 1010 minecraft:end_stone')
    session.run(f'tp @s {X} {Y} {Z-6} 0 0')
    session.wait_ticks(40)
    # 🤖 Agent: A stone platform with a pool, sand and a log/leaf pair; every scene camera stands on stone.
    session.run(f'fill {X-8} {Y-2} {Z-8} {X+8} {Y-2} {Z+8} minecraft:stone')
    session.run(f'fill {X-8} {Y-1} {Z-8} {X+8} {Y-1} {Z+8} minecraft:stone')
    session.run(f'fill {X-30} {Y-1} {Z-34} {X-16} {Y-1} {Z-20} minecraft:stone')
    session.run(f'fill {X-4} {Y-1} {Z-4} {X+4} {Y-1} {Z+4} minecraft:water')
    session.run(f'setblock {X+6} {Y} {Z-6} minecraft:oak_log')
    session.run(f'setblock {X+6} {Y+1} {Z-6} minecraft:oak_leaves[persistent=true]')
    # 🤖 Agent: A lit room east of the pool.
    rx = X + 24
    session.run(f'fill {rx-6} {Y-1} {Z-6} {rx+6} {Y+6} {Z+6} minecraft:smooth_stone hollow')
    for x, z, block in ((-4, 4, 'torch'), (4, 4, 'lantern'), (0, 5, 'glowstone'), (-2, -4, 'soul_torch')):
        session.run(f'setblock {rx+x} {Y} {Z+z} minecraft:{block}')
    session.run(f'setblock {rx+3} {Y-1} {Z-3} minecraft:lava')
    # 🤖 Agent: Stained glass before a white wall.
    gx = X - 24
    session.run(f'fill {gx-5} {Y-2} {Z-6} {gx+5} {Y-2} {Z+5} minecraft:stone')
    session.run(f'fill {gx-5} {Y-1} {Z+6} {gx+5} {Y+5} {Z+6} minecraft:white_concrete')
    session.run(f'fill {gx-5} {Y-1} {Z-6} {gx+5} {Y-1} {Z+5} minecraft:stone')
    for i, colour in enumerate(('red', 'lime', 'blue', 'yellow', 'magenta')):
        session.run(f'fill {gx-5+2*i} {Y} {Z+2} {gx-4+2*i} {Y+2} {Z+2} minecraft:{colour}_stained_glass')
        session.run(f'setblock {gx-5+2*i} {Y+3} {Z} minecraft:{colour}_stained_glass_pane')
    # 🤖 Agent: Frozen entities: no AI, no gravity, fixed rotation.
    still = 'NoAI:1b,Silent:1b,NoGravity:1b,Rotation:[180f,0f]'
    for kind, dx, dz in (('cow', -3.5, 0.5), ('spider', 3.5, 0.5), ('armor_stand', 0.5, 3.5)):
        session.run(f'summon minecraft:{kind} {X-23+dx} {Y} {Z-30+dz} {{{still}}}')
    session.run('damage @e[type=minecraft:cow,limit=1] 1')
    session.wait_ticks(40)


def shoot(session: Session, out: Path, scene: str):
    where, day_time, (x, y, z), yaw, pitch, ui, weather = SCENES[scene]
    session.set_scene_time(where, day_time)
    session.run(f'execute in minecraft:{where} run tp @s {x} {y} {z} {yaw} {pitch}')
    session.checked(f'look {yaw} {pitch}')
    session.checked('options-set renderClouds false')
    session.checked('options-set vignette false')
    if weather == 'rain':
        session.run(f'execute in minecraft:{where} run weather rain 1000000')
    else:
        session.run('weather clear 1000000')
    session.wait_ready()
    session.wait_ticks(60)
    if 'chat' in ui:
        session.checked('options-set chatVisibility 0')
        for colour in ('white', 'yellow', 'red', 'aqua'):
            session.run(f'tellraw @s {{"text":"Chat over the light: {colour} text on '
                        f'its background","color":"{colour}"}}')
    if 'pause' in ui:
        session.checked('key esc tap')
        session.checked('wait-for screen paused')
    if 'creative' in ui:
        session.checked('key e tap')
        session.checked('wait-for screen creative')
    if 'chat_screen' in ui:
        session.checked('key t tap')
        session.checked('wait-for screen chat')
    if 'options' in ui:
        session.checked('options video')
        session.checked('wait-for screen options')
    # 🤖 Agent: #7989 pins the frame's clocks inside a capture; a bare snap is gone, so only read them here.
    session.verify_scene(scene, session.clocks())
    session.screenshot(out / f'{scene}.png')
    if ui:
        session.checked('close')
        session.checked('resume')
        session.checked('release')
    session.checked('options-set chatVisibility 2')
    session.run('weather clear 1000000')
    session.wait_ticks(60)


def frame_problem(path: Path, size=SIZE):
    """Why `path` is not one whole PNG frame of `size` (tools/png_exact.py checks the container), or None."""
    try:
        width, height, _, _, _ = png_exact.decode(path)
    except (OSError, ValueError) as error:
        return str(error)
    if (width, height) != tuple(size):
        return f'{path} is {width}x{height}, not {size[0]}x{size[1]}'
    return None


def compare_exact(a: Path, b: Path, diff: Path, size=SIZE):
    """Exact comparison of two png_exact-checked frames of `size`; a difference writes its diff image."""
    frames = []
    for path in (a, b):
        if not path.is_file():
            return {'ok': False, 'difference': f'missing capture: {path}'}
        problem = frame_problem(path, size)
        if problem:
            return {'ok': False, 'difference': problem}
        frames.append(png_exact.decode(path))
    left, right = frames
    if left[:3] != right[:3] or left[4] != right[4]:
        return {'ok': False, 'difference': f'size or format differs: {left[:3]} against {right[:3]}'}
    # 🤖 Agent: The strict decode above is the only way into equality, so a broken container cannot compare equal.
    if left[3] == right[3]:
        return {'ok': True, 'difference': None, 'diff': None}
    diff.parent.mkdir(parents=True, exist_ok=True)
    problem = compare(a, b, diff)
    return {'ok': problem is None, 'difference': problem,
            'diff': None if problem is None else str(diff)}


def run_scene_set(run_dir: Path, label: str, scenes, display: PrivateDisplay):
    out = run_dir / 'shots' / label
    out.mkdir(parents=True, exist_ok=True)
    session, started = None, time.monotonic()
    try:
        session = Session(label, display, run_dir)
        session.connect()
        prepare(session)
        boot = time.monotonic() - started
        for scene in scenes:
            shoot(session, out, scene)
        return {'label': label, 'boot_seconds': round(boot, 2),
                'seconds': round(time.monotonic() - started, 2),
                'shots': {scene: str(out / f'{scene}.png') for scene in scenes}}
    finally:
        if session is not None:
            session.close()


def diagnostic_tail(run_dir: Path, lines=20):
    """The end of every client log a failed run left, so its reason outlives the folder's removal."""
    found = []
    for log_path in sorted((run_dir / 'games').glob('*/client.log')):
        try:
            tail = log_path.read_text(errors='replace').strip().splitlines()[-lines:]
        except OSError:
            continue
        if tail:
            found.append(f'{log_path}:\n' + '\n'.join('  ' + line for line in tail))
    return '\n'.join(found)


def prune_scratch(run_dir: Path):
    """Drop the given homes and each game folder but its client log, keeping shots, diff images and the report."""
    shutil.rmtree(run_dir / 'home', ignore_errors=True)
    for game in (run_dir / 'games').glob('*'):
        for child in game.iterdir():
            if child.name == 'client.log':
                continue
            if child.is_dir():
                shutil.rmtree(child, ignore_errors=True)
            else:
                child.unlink(missing_ok=True)


def main(argv=None):
    global BINARY
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--sample', type=int, default=None,
                        help='scenes to sample from the selected ones (default: every selected scene)')
    parser.add_argument('--scenes')
    parser.add_argument('--display', default=None,
                        help="number for this run's own Xvfb (default: claim a free one; :0 and :99 are refused)")
    parser.add_argument('--binary', type=Path, default=BINARY,
                        help='sunrise-client built with --profile fast (default: target/fast)')
    parser.add_argument('--keep', action='store_true')
    args = parser.parse_args(argv)
    try:
        sample = resolve_scenes(args.scenes, args.sample)
    except ValueError as error:
        parser.error(str(error))
    BINARY = args.binary.expanduser().resolve()
    if not BINARY.is_file():
        parser.error(f'--binary {args.binary}: no such file')
    RUN.mkdir(parents=True, exist_ok=True)
    display = None
    try:
        display = PrivateDisplay(args.display)
    except CaptureError as error:
        parser.error(str(error))
    run_dir, keep = None, args.keep
    try:
        # 🤖 Agent: A fresh run folder per invocation: two runs, or two people's runs, cannot share a game folder or shot.
        run_dir = Path(tempfile.mkdtemp(prefix=time.strftime('%Y%m%d-%H%M%S-'), dir=RUN))
        report = {'display': display.name, 'display_pid': display.pid, 'size': SIZE, 'sample': sample,
                  'comparison': 'exact pixel equality (tools/test_frame_identity_parity.compare)', 'runs': {}}

        batched = run_scene_set(run_dir, 'batched', sample, display)
        shuffled = run_scene_set(run_dir, 'shuffled', list(reversed(sample)), display)
        report['runs']['batched'] = batched
        report['runs']['shuffled'] = shuffled

        alone, alone_seconds = {}, 0.0
        for scene in sample:
            started = time.monotonic()
            run = run_scene_set(run_dir, f'alone-{scene}', [scene], display)
            alone_seconds += time.monotonic() - started
            alone[scene] = run['shots'][scene]
        report['runs']['alone'] = {'boots': len(sample), 'seconds': round(alone_seconds, 2)}

        neutrality = []
        for scene in sample:
            neutrality.append({
                'scene': scene,
                'alone': compare_exact(Path(batched['shots'][scene]), Path(alone[scene]),
                                       run_dir / 'diff' / f'{scene}-alone.png'),
                'shuffled': compare_exact(Path(batched['shots'][scene]), Path(shuffled['shots'][scene]),
                                          run_dir / 'diff' / f'{scene}-shuffled.png'),
            })
        report['neutrality'] = neutrality
        report['neutral'] = all(row['alone']['ok'] and row['shuffled']['ok'] for row in neutrality)
        report_path = run_dir / 'render-report.json'
        report_path.write_text(json.dumps(report, indent=2) + '\n', encoding='utf-8')
        keep = args.keep or not report['neutral']

        print(json.dumps({'neutral': report['neutral'], 'scenes': sample,
                          'report': str(report_path) if keep else None,
                          'batched_seconds': batched['seconds'], 'alone_seconds': report['runs']['alone']['seconds']},
                         indent=2))
        for row in neutrality:
            for mode in ('alone', 'shuffled'):
                result = row[mode]
                print(row['scene'], mode, 'identical' if result['ok'] else f'differs: {result["difference"]}')
        return 0 if report['neutral'] else 1
    except BaseException:
        tail = diagnostic_tail(run_dir) if run_dir is not None else ''
        if tail:
            print(tail, file=sys.stderr)
        raise
    finally:
        # 🤖 Agent: One owner for the display and the folder: an interrupt cannot leave Xvfb, sockets or homes behind.
        if display is not None:
            display.close()
        if run_dir is not None:
            if keep:
                prune_scratch(run_dir)
                print('captures, report and diff images in', run_dir, file=sys.stderr if sys.exc_info()[0] else sys.stdout)
            else:
                shutil.rmtree(run_dir, ignore_errors=True)


if __name__ == '__main__':
    sys.exit(main())
