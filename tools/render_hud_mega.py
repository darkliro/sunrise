#!/usr/bin/env python3
"""Boot the client once per scene set on a private Xvfb and compare every capture exactly."""
from __future__ import annotations

import argparse
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import lab  # noqa: E402
from tools.render_vanilla_capture import CaptureError, PrivateDisplay  # noqa: E402
from tools.test_frame_identity_parity import compare, read_png  # noqa: E402

RUN = ROOT / '.local' / 'render-hud'
# 🤖 Agent: `cargo build --profile fast -p sunrise-game --bin sunrise-client` puts it here; `--binary` picks another.
BINARY = Path(os.environ.get('SUNRISE_CLIENT_BIN', lab.cargo_target() / 'fast' / 'sunrise-client'))
SIZE = (854, 480)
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
# 🤖 Agent: weather -> (rain, thunder), the levels a snap reaches after the scene's weather command.
WEATHER = {'clear': (0.0, 0.0), 'rain': (1.0, 0.0)}


class Ctl:
    def __init__(self, socket_path: Path):
        self.socket = socket.socket(socket.AF_UNIX)
        self.socket.settimeout(300)
        self.socket.connect(str(socket_path))
        self.file = self.socket.makefile('rwb', buffering=0)

    def __call__(self, line: str, timeout: float = 300):
        self.socket.settimeout(timeout)
        self.file.write((line + '\n').encode())
        data = b''
        while not data.endswith(b'\n'):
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
            self.file.close()
            self.socket.close()
        except OSError:
            pass


class Session:
    """One game boot in its own game folder and log, driven by the control socket."""

    def __init__(self, label: str, display: str, run_dir: Path):
        self.label = label
        self.folder = run_dir / 'games' / label
        shutil.rmtree(self.folder, ignore_errors=True)
        self.folder.mkdir(parents=True)
        (self.folder / 'options.txt').write_text(
            'chatVisibility:2\ntutorialStep:none\npauseOnLostFocus:false\nrenderClouds:false\nvignette:false\n')
        self.log_path = self.folder / 'client.log'
        # 🤖 Agent: The socket lives in a private short-path folder that close() removes, as the game needs short paths.
        self.socket_dir = None
        self.log = None
        self.ctl = None
        env = lab.game_env(SUNRISE_STILL='1')
        env['DISPLAY'] = display
        # 🤖 Agent: A child on this private X display must not reach the session's Wayland or X authority.
        for key in ('WAYLAND_DISPLAY', 'WAYLAND_SOCKET', 'XAUTHORITY'):
            env.pop(key, None)
        try:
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
            if self.log:
                self.log.close()
            if self.socket_dir:
                shutil.rmtree(self.socket_dir, ignore_errors=True)
            raise
        self.started = time.monotonic()

    def connect(self, timeout=240):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                tail = self.log_path.read_text(errors='replace')[-1500:]
                raise RuntimeError(f'{self.label}: client exited: {tail}')
            if self.socket.exists():
                try:
                    self.ctl = Ctl(self.socket)
                    self.ensure_world(deadline)
                    return
                except OSError:
                    if self.ctl is not None:
                        self.ctl.close()
                    self.ctl = None
            time.sleep(min(0.3, max(0.0, deadline - time.monotonic())))
        raise RuntimeError(f'{self.label}: no control socket after {timeout}s')

    def ensure_world(self, deadline):
        """Wait for the world under the boot screen, then open the creative world, before `deadline`."""
        status = {}
        for _ in range(40):
            if time.monotonic() >= deadline:
                break
            status = self.checked('status', 60)
            if status.get('chunks', 0) > 0:
                self.wait_ready(deadline)
                return
            if status.get('pause_menu'):
                self.checked('close')
            self.wait_ticks(20)
        if time.monotonic() < deadline:
            self.checked('open hud 7 creative', 180)
        for _ in range(600):
            if time.monotonic() >= deadline:
                break
            status = self.checked('status', 60)
            if status.get('chunks', 0) > 0:
                self.wait_ready(deadline)
                return
            self.wait_ticks(20)
        raise RuntimeError(f'{self.label}: world never loaded: {status.get("chunks")} chunks')

    def wait_ready(self, deadline=None, timeout=300):
        end = time.monotonic() + timeout
        if deadline is not None:
            end = min(end, deadline)
        while time.monotonic() < end:
            status = self.checked('status', 60)
            if (status.get('player') is not None and status.get('pending_chunks') == 0
                    and (status.get('server') or {}).get('loaded') is not False):
                return status
            self.wait_ticks(10)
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

    def wait_ticks(self, ticks=30):
        self.checked(f'wait {ticks}', 300)

    def screenshot(self, path: Path):
        """Take the shot, then require the reply's size, the file's existence, its mtime and its PNG header."""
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

    def snap(self):
        """Pin every clock the next frame draws with (#7989's capture-scoped `render-clocks snap`)."""
        reply = self.checked('render-clocks snap', 120)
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

    def verify_scene(self, scene: str, snap):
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
        if snap.get('rain') != rain_target:
            problems.append(f'rain level {snap.get("rain")}, scene asks for {rain_target}')
        if snap.get('rain_level') != [rain_target, rain_target]:
            problems.append(f'rain levels {snap.get("rain_level")}, scene asks for [{rain_target}, {rain_target}]')
        if snap.get('thunder') != thunder_target:
            problems.append(f'thunder level {snap.get("thunder")}, scene asks for {thunder_target}')
        if snap.get('thunder_level') != [thunder_target, thunder_target]:
            problems.append(f'thunder levels {snap.get("thunder_level")}, '
                            f'scene asks for [{thunder_target}, {thunder_target}]')
        if problems:
            raise RuntimeError(f'{self.label}: {scene} is not the scene it claims: ' + '; '.join(problems))
        return status

    def close(self):
        """Reap the client and remove the socket folder, whatever its shutdown reply was."""
        try:
            if self.ctl:
                try:
                    self.ctl('quit', 120)
                except (OSError, RuntimeError, ValueError):
                    pass
                try:
                    self.ctl.close()
                except OSError:
                    pass
                self.ctl = None
            if self.process is not None:
                try:
                    self.process.wait(60)
                except subprocess.TimeoutExpired:
                    self.process.kill()
                    self.process.wait()
        finally:
            if self.log is not None:
                self.log.close()
            if self.socket_dir is not None:
                shutil.rmtree(self.socket_dir, ignore_errors=True)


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
    session.snap()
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
    snap = session.snap()
    session.verify_scene(scene, snap)
    session.screenshot(out / f'{scene}.png')
    if ui:
        session.checked('close')
        session.checked('resume')
        session.checked('release')
    session.checked('options-set chatVisibility 2')
    session.run('weather clear 1000000')
    session.wait_ticks(60)


def frame_problem(path: Path):
    """Why `path` is not a complete PNG frame of SIZE, or None."""
    try:
        width, height, bpp, raw, _ = read_png(path)
    except (OSError, ValueError, TypeError, KeyError, struct.error, zlib.error) as error:
        return f'{path}: {error}'
    if (width, height) != SIZE:
        return f'{path} is {width}x{height}, not {SIZE[0]}x{SIZE[1]}'
    stride = width * bpp + 1
    if len(raw) != height * stride:
        return f'{path}: {len(raw)} filtered bytes, a {width}x{height} frame has {height * stride}'
    for y in range(height):
        kind = raw[y * stride]
        if kind > 4:
            return f'{path}: scanline {y} has filter {kind}'
    return None


def compare_exact(a: Path, b: Path, diff: Path):
    """Exact comparison by frame_identity's comparator; a difference writes its diff image."""
    for path in (a, b):
        if not path.is_file():
            return {'ok': False, 'difference': f'missing capture: {path}'}
        problem = frame_problem(path)
        if problem:
            return {'ok': False, 'difference': problem}
    diff.parent.mkdir(parents=True, exist_ok=True)
    problem = compare(a, b, diff)
    return {'ok': problem is None, 'difference': problem,
            'diff': None if problem is None else str(diff)}


def run_scene_set(run_dir: Path, label: str, scenes, display: str):
    out = run_dir / 'shots' / label
    out.mkdir(parents=True, exist_ok=True)
    session = Session(label, display, run_dir)
    started = time.monotonic()
    try:
        session.connect()
        prepare(session)
        boot = time.monotonic() - started
        for scene in scenes:
            shoot(session, out, scene)
        return {'label': label, 'boot_seconds': round(boot, 2),
                'seconds': round(time.monotonic() - started, 2),
                'shots': {scene: str(out / f'{scene}.png') for scene in scenes}}
    finally:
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


def main(argv=None):
    global BINARY
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--sample', type=int, default=None,
                        help='scenes to sample from the selected ones (default: every selected scene)')
    parser.add_argument('--scenes')
    parser.add_argument('--display', default=None,
                        help="display number for this run's own Xvfb (default: Xvfb picks a free one)")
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
    try:
        display = PrivateDisplay(args.display)
    except CaptureError as error:
        parser.error(str(error))
    run_dir = None
    try:
        # 🤖 Agent: A fresh run folder per invocation: two runs, or two people's runs, cannot share a game folder or shot.
        run_dir = Path(tempfile.mkdtemp(prefix=time.strftime('%Y%m%d-%H%M%S-'), dir=RUN))
        report = {'display': display.name, 'size': SIZE, 'sample': sample,
                  'comparison': 'exact pixel equality (tools/test_frame_identity_parity.compare)', 'runs': {}}

        batched = run_scene_set(run_dir, 'batched', sample, display.name)
        shuffled = run_scene_set(run_dir, 'shuffled', list(reversed(sample)), display.name)
        report['runs']['batched'] = batched
        report['runs']['shuffled'] = shuffled

        alone, alone_seconds = {}, 0.0
        for scene in sample:
            started = time.monotonic()
            run = run_scene_set(run_dir, f'alone-{scene}', [scene], display.name)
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
        if keep:
            print('captures, report and diff images in', run_dir)
        else:
            shutil.rmtree(run_dir, ignore_errors=True)
        return 0 if report['neutral'] else 1
    except BaseException:
        tail = diagnostic_tail(run_dir) if run_dir is not None else ''
        if tail:
            print(tail, file=sys.stderr)
        if run_dir is not None:
            if args.keep:
                print('run folder kept at', run_dir, file=sys.stderr)
            else:
                shutil.rmtree(run_dir, ignore_errors=True)
        raise
    finally:
        display.close()


if __name__ == '__main__':
    sys.exit(main())
