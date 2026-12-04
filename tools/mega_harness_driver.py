#!/usr/bin/env python3
"""Spatial mega-harness driver: many parity clusters in one JVM and Sunrise boot, each on its own plot."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import sys
import tempfile
import time
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import parity_paths, process_tree  # noqa: E402

SPACING = 16
PLOT_Y = 200
PLOT_SIZE = 16
MAX_FORCELOAD_CHUNKS = 256
CONTROL_PLOT = -1
PREAMBLE_GROUP = '__preamble__'
QUARANTINE = ROOT / 'tools' / 'quarantine.json'
RECHECK_REPORT = ROOT / '.local' / 'turbo' / 'quarantine-recheck.json'
LAST_RUN = ROOT / '.local' / 'turbo' / 'turbo-last.json'

# Mirrors the runner's recorded-op set; the toolkit test re-reads it from the runner source.
RECORDED_KINDS = frozenset({
    'falling', 'destroy_progress', 'weather_state', 'chunk_ready', 'server_distances',
    'map_state', 'frame_map_state', 'light', 'player_state', 'player_loop', 'mob_anger',
    'projectile_saved_type', 'raid_state', 'menu_state', 'craft_menu_state', 'map_files',
    'merchant_state', 'merchant_saved_stats',
})

GAMERULES = (
    ('spawn_mobs', 'false'), ('mob_drops', 'false'), ('entity_drops', 'false'),
    ('advance_time', 'false'), ('advance_weather', 'false'),
    ('spawn_wandering_traders', 'false'), ('spawn_patrols', 'false'),
    ('spawn_phantoms', 'false'), ('spawn_wardens', 'false'),
    ('show_advancement_messages', 'false'), ('random_tick_speed', '0'),
    # 26.3 replaced doFireTick with an integer radius (default 128); 0 stops spread near the owner.
    ('fire_spread_radius_around_player', '0'),
)

# Ops that draw from the shared RNG; a seed after one of them leaves the draw unseeded.
RANDOM_DRAW_OPS = frozenset({'random_tick', 'tick'})

RESERVED_GROUP_IDS = frozenset({'setup', '__preamble__'})

PREAMBLE_CHECKS = (
    # (command, label, expected result or None) recorded after the unrecorded setting.
    ('/gamerule spawn_mobs', 'check-spawn_mobs', 0),
    ('/gamerule mob_drops', 'check-mob_drops', 0),
    ('/gamerule entity_drops', 'check-entity_drops', 0),
    ('/gamerule advance_time', 'check-advance-time', 0),
    ('/gamerule advance_weather', 'check-advance-weather', 0),
    ('/gamerule spawn_wandering_traders', 'check-spawn_wandering_traders', 0),
    ('/gamerule spawn_patrols', 'check-spawn-patrols', 0),
    ('/gamerule spawn_phantoms', 'check-spawn-phantoms', 0),
    ('/gamerule spawn_wardens', 'check-spawn-wardens', 0),
    ('/gamerule show_advancement_messages', 'check-show-advancement-messages', 0),
    ('/gamerule random_tick_speed', 'check-random_tick_speed', 0),
    ('/gamerule fire_spread_radius_around_player', 'check-fire-spread-radius', 0),
    ('/difficulty', 'check-difficulty', 2),
    # 26.3 has no daytime element: query absolute time and require the 1000 ticks /time set installs.
    ('/time query time', 'check-time', 1000),
    ('/weather clear 1t', 'check-weather', 1),
)

ISOLATION_CONTRACT = {
    'shared': ['world_seed', 'gametime_base', 'random_sequences'],
    'reset_before_each_cluster': ['gamerules', 'time', 'weather', 'difficulty',
                                  'scoreboard', 'worldborder', 'tick_state',
                                  'owner_gamemode', 'owner_position', 'entities'],
    'per_plot': ['terrain', 'walls', 'forceload_ticket'],
    'rng': 'shared; random_tick is not admitted until the runner and oracles execute it',
}

RUNNERS = {}


def runner_module(root=None):
    """The strict comparator from *root*'s checkout (the driver's own by default)."""
    base = _root(root)
    key = str(base)
    if key in RUNNERS:
        return RUNNERS[key]
    path = base / 'tools' / 'test_command_exec_parity.py'
    if not path.is_file():
        raise SystemExit(f'mega-harness: comparator not found in {base}: {path}')
    if base == ROOT.resolve():
        from tools import test_command_exec_parity as module
    else:
        import importlib.util
        spec = importlib.util.spec_from_file_location(f'mega_runner_{abs(hash(key))}', path)
        module = importlib.util.module_from_spec(spec)
        sys.path.insert(0, str(base))
        try:
            spec.loader.exec_module(module)
        finally:
            sys.path.remove(str(base))
    RUNNERS[key] = module
    return module


def _root(root=None) -> Path:
    return parity_paths.resolve_root(root or ROOT)


def _quarantine_file(root=None) -> Path:
    return QUARANTINE if root is None else _root(root) / 'tools' / 'quarantine.json'


def _raw_quarantine(path):
    path = Path(path)
    if not path.exists():
        return []
    try:
        raw = json.loads(path.read_text(encoding='utf-8'))
    except (OSError, ValueError) as error:
        raise SystemExit(f'mega-harness: malformed quarantine file {path}: {error}')
    if not isinstance(raw, list):
        raise SystemExit(f'mega-harness: malformed quarantine file {path}: expected a list')
    return raw


def quarantine_entries(path=None):
    """Quarantine entries as dicts with id/reason/repro, metadata preserved."""
    raw = _raw_quarantine(path or QUARANTINE)
    out = []
    for item in raw:
        if isinstance(item, str):
            out.append({'id': item, 'reason': '', 'repro': ''})
        elif isinstance(item, dict) and item.get('id'):
            entry = dict(item)
            entry.setdefault('reason', '')
            entry.setdefault('repro', '')
            out.append(entry)
    return out


def quarantine_ids(path=None):
    return [entry['id'] for entry in quarantine_entries(path)]


def plot_origin(index: int):
    return index * SPACING, PLOT_Y, 0


def cmd_ops(text, label, record=True, expect_result=None):
    op = {'op': 'cmd', 'cmd': text, 'label': label}
    if not record:
        op['record'] = False
    if expect_result is not None:
        op['expect_result'] = expect_result
    return op


def _plot_indices(count):
    return list(range(count)) if isinstance(count, int) else sorted(set(count))


def _plot_chunks(count):
    return [[index, 0] for index in _plot_indices(count)] + [[CONTROL_PLOT, 0]]


def plot_chunk_count():
    """Chunks one plot footprint spans; vanilla rejects rectangles over 256."""
    return ((PLOT_SIZE + 15) // 16) ** 2


def forceload_requests(count):
    """One `/forceload add` per plot: each 16x16 footprint is exactly one chunk."""
    if plot_chunk_count() > MAX_FORCELOAD_CHUNKS:
        raise SystemExit(f'mega-harness: a {PLOT_SIZE}x{PLOT_SIZE} plot spans '
                         f'{plot_chunk_count()} chunks; vanilla accepts {MAX_FORCELOAD_CHUNKS}')
    ops = []
    control_x = CONTROL_PLOT * SPACING
    ops.append(cmd_ops(f'/forceload add {control_x} 0', 'control-force', expect_result=1))
    for index in _plot_indices(count):
        x, _, z = plot_origin(index)
        ops.append(cmd_ops(f'/forceload add {x} {z}', f'plot-{index}-force',
                           expect_result=1))
    return ops


def _scoreboard_objectives(clusters):
    """Objectives any selected cluster declares, removed before every cluster to stop score leaks."""
    objectives = []
    for cluster in clusters:
        for op in cluster.get('ops') or ():
            if op.get('op') != 'cmd':
                continue
            match = re.fullmatch(r'/scoreboard objectives add (\S+) (?:\S+)(?: .*)?', op.get('cmd', ''))
            if match and match.group(1) not in objectives:
                objectives.append(match.group(1))
    return objectives


def reset_ops(objectives=()):
    """Unrecorded state reset applied before every cluster (isolation contract)."""
    ops = [cmd_ops(f'/gamerule {rule} {value}', f'reset-{rule}', record=False)
           for rule, value in GAMERULES]
    control_x, control_y, control_z = plot_origin(CONTROL_PLOT)
    ops += [
        cmd_ops('/difficulty normal', 'reset-difficulty', record=False),
        cmd_ops('/time set 1000', 'reset-time', record=False),
        cmd_ops('/weather clear 1t', 'reset-weather', record=False),
        cmd_ops('/tick unfreeze', 'reset-tick-state', record=False),
        cmd_ops('/worldborder center 0 0', 'reset-worldborder-center', record=False),
        cmd_ops('/worldborder set 29999984', 'reset-worldborder-size', record=False),
        cmd_ops('/gamemode creative @s', 'reset-gamemode', record=False),
        cmd_ops(f'/tp @s {control_x + 8}.5 {control_y + 1} {control_z + 8}.5 0 0',
                'reset-owner-position', record=False),
        cmd_ops('/kill @e[type=!player]', 'reset-entities', record=False),
        cmd_ops('/scoreboard players reset *', 'reset-scoreboard-players', record=False),
    ]
    for objective in objectives:
        ops.append(cmd_ops(f'/scoreboard objectives remove {objective}',
                           f'reset-scoreboard-{_slug(objective)}', record=False))
    return ops


def _block_check(ops, x, y, z, block, label):
    ops.append(cmd_ops(f'/execute if block {x} {y} {z} {block}', label, expect_result=1))


def preamble(count, walls: bool = True):
    """Shared world state and one isolated stone plot per selected cluster."""
    ops = []
    setup = lambda text, label: ops.append(cmd_ops(text, label, record=False))
    for rule, value in GAMERULES:
        setup(f'/gamerule {rule} {value}', f'rule-{rule}')
    setup('/difficulty normal', 'difficulty')
    setup('/time set 1000', 'time')
    setup('/gamemode creative @s', 'owner-mode')
    setup('/kill @e[type=!player]', 'kill-leftovers')
    # Recorded probes: preamble state must match on both engines before the first fill.
    for text, label, expected in PREAMBLE_CHECKS:
        ops.append(cmd_ops(text, label, expect_result=expected))
    # Force-load every plot before any fill so no fill lands in an unloaded chunk.
    ops.extend(forceload_requests(count))
    # Fill counts depend on terrain, so record them for strict cross-engine comparison only.
    build = lambda text, label: ops.append(cmd_ops(text, label))
    control_x, _, control_z = plot_origin(CONTROL_PLOT)
    build(f'/fill {control_x} {PLOT_Y - 1} {control_z} '
          f'{control_x + PLOT_SIZE - 1} {PLOT_Y - 1} {control_z + PLOT_SIZE - 1} stone',
          'control-floor')
    build(f'/fill {control_x} {PLOT_Y} {control_z} '
          f'{control_x + PLOT_SIZE - 1} {PLOT_Y + 4} {control_z + PLOT_SIZE - 1} air',
          'control-air')
    _block_check(ops, control_x + 8, PLOT_Y - 1, control_z + 8, 'stone', 'control-floor-check')
    _block_check(ops, control_x + 8, PLOT_Y + 2, control_z + 8, 'air', 'control-air-check')
    for index in _plot_indices(count):
        x, y, z = plot_origin(index)
        build(f'/fill {x} {y - 1} {z} {x + PLOT_SIZE - 1} {y - 1} {z + PLOT_SIZE - 1} stone',
              f'plot-{index}-floor')
        build(f'/fill {x} {y} {z} {x + PLOT_SIZE - 1} {y + 4} {z + PLOT_SIZE - 1} air',
              f'plot-{index}-air')
        _block_check(ops, x + 8, y - 1, z + 8, 'stone', f'plot-{index}-floor-check')
        _block_check(ops, x + 8, y + 2, z + 8, 'air', f'plot-{index}-air-check')
        if walls:
            build(f'/fill {x} {y} {z} {x + PLOT_SIZE - 1} {y + 2} {z} barrier',
                  f'plot-{index}-wall-s')
            build(f'/fill {x} {y} {z + PLOT_SIZE - 1} '
                  f'{x + PLOT_SIZE - 1} {y + 2} {z + PLOT_SIZE - 1} barrier',
                  f'plot-{index}-wall-n')
            build(f'/fill {x} {y} {z} {x} {y + 2} {z + PLOT_SIZE - 1} barrier',
                  f'plot-{index}-wall-w')
            build(f'/fill {x + PLOT_SIZE - 1} {y} {z} '
                  f'{x + PLOT_SIZE - 1} {y + 2} {z + PLOT_SIZE - 1} barrier',
                  f'plot-{index}-wall-e')
            for side, (cx, cz) in (('s', (x + 8, z)), ('n', (x + 8, z + PLOT_SIZE - 1)),
                                   ('w', (x, z + 8)), ('e', (x + PLOT_SIZE - 1, z + 8))):
                _block_check(ops, cx, y, cz, 'barrier', f'plot-{index}-wall-{side}-check')
    setup(f'/tp @s {control_x + 8}.5 {PLOT_Y + 1} {control_z + 8}.5 0 0', 'owner-position')
    ops.append({'op': 'settle', 'required_chunks': _plot_chunks(count)})
    ops.append({'op': 'tick', 'n': 2})
    setup('/kill @e[type=!player]', 'kill-after-settle')
    return ops


def _recorded(op):
    if op['op'] in ('tick', 'random_tick'):
        return bool(op.get('record'))
    if op['op'] in RECORDED_KINDS:
        return True
    return op['op'] == 'cmd' and op.get('record', True)


def _slug(text):
    return re.sub(r'[^a-zA-Z0-9_.-]+', '_', text).strip('_')[:120]


def _label_map(cluster):
    out = []
    for op in cluster['ops']:
        if not _recorded(op):
            continue
        if op['op'] in ('tick', 'random_tick'):
            out.append(f'#{op["op"]}')
        else:
            out.append(op.get('label') or op.get('cmd') or f'#{op["op"]}')
    return out


_TYPED_NUMBER = re.compile(r'^(-?(?:\d+(?:\.\d*)?|\.\d+))(?:[bBsSlLfFdD])$')
_PLAIN_NUMBER = re.compile(r'^(-?(?:\d+(?:\.\d*)?|\.\d+))$')


def normalize_scalar(value):
    """Canonical scalar for *diagnostics only*; the verdict uses strict compare."""
    if isinstance(value, bool):
        return value
    if isinstance(value, (int, float)):
        if isinstance(value, float) and value.is_integer():
            return int(value)
        return value
    if value is None:
        return None
    if isinstance(value, str):
        text = value.strip()
        if text.startswith('"') and text.endswith('"') and len(text) >= 2:
            text = text[1:-1]
        match = _TYPED_NUMBER.match(text) or _PLAIN_NUMBER.match(text)
        if match:
            number = float(match.group(1))
            return int(number) if number.is_integer() else number
        lowered = text.lower()
        if lowered in ('true', 'false'):
            return lowered == 'true'
    return value


def _is_chat_segment(value):
    return (isinstance(value, (list, tuple)) and len(value) == 2 and isinstance(value[1], (list, tuple))
            and len(value[1]) >= 2 and all(isinstance(flag, bool) for flag in value[1][1:])
            and (value[1][0] is None or isinstance(value[1][0], (int, float, str))))


def canonical(value):
    """Diagnostic view: strip chat styles, sort mapping keys, normalise scalars."""
    if isinstance(value, dict):
        return {key: canonical(value[key]) for key in sorted(value)}
    if isinstance(value, (list, tuple)):
        if _is_chat_segment(value):
            return canonical(value[0])
        return [canonical(item) for item in value]
    return normalize_scalar(value)


def _flatten(value, prefix=''):
    if isinstance(value, dict):
        for key in sorted(value):
            yield from _flatten(value[key], f'{prefix}.{key}' if prefix else str(key))
    elif isinstance(value, list):
        for index, item in enumerate(value):
            yield from _flatten(item, f'{prefix}[{index}]')
    else:
        yield prefix, value


def _short(value, limit=100):
    text = json.dumps(value, ensure_ascii=False, sort_keys=True)
    return text if len(text) <= limit else text[:limit - 1] + '…'


def diff_fields(vanilla, rust, limit=60):
    """Concise one-line-per-field diagnostic diff (canonical view)."""
    left = dict(_flatten(canonical(vanilla)))
    right = dict(_flatten(canonical(rust)))
    rows = []
    for path in sorted(set(left) | set(right)):
        if left.get(path) != right.get(path):
            rows.append(f'{path}: vanilla={_short(left.get(path))} rust={_short(right.get(path))}')
            if len(rows) >= limit:
                rows.append(f'... {len(set(left) | set(right)) - limit} more differing field(s)')
                break
    return rows


def _recorded_ops(cluster):
    return [op for op in cluster['ops'] if _recorded(op)]


def failure_signature(kind, vanilla, rust, module=None):
    """The same-failure key: kind, command and both engines' strict-visible feedback."""
    module = module or runner_module()
    extras = json.dumps([vanilla.get('components'), vanilla.get('results'), vanilla.get('state')],
                        sort_keys=True)
    other = json.dumps([rust.get('components'), rust.get('results'), rust.get('state')],
                       sort_keys=True)
    return [kind, str(vanilla.get('cmd', '')), module.masked(vanilla), module.masked(rust),
            extras, other]


def _json_exact(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True)


def typed_mismatch(vanilla, rust, ignore=()):
    """Type-exact JSON fields: ``false``/``0`` and ``1``/``1.0`` are different."""
    for field in ('components', 'results', 'state'):
        if field not in ignore and _json_exact(vanilla.get(field)) != _json_exact(rust.get(field)):
            return field
    return None


def strict_mismatches(vanilla, rust, recorded_ops, module=None):
    """Every position where the runner's strict contract differs, with signature."""
    if len(vanilla) != len(rust):
        raise ValueError(f'record count differs: vanilla {len(vanilla)} rust {len(rust)}')
    module = module or runner_module()
    rows = []
    for position, (left, right) in enumerate(zip(vanilla, rust)):
        if left.get('cmd') != right.get('cmd'):
            kind = 'command'
        else:
            comparison = (recorded_ops[position] or {}).get('comparison')
            kind = module.compare(left, right, comparison)
            if kind is None and comparison is None:
                # The runner's /debug stop exemption only covers results; components and state stay exact.
                ignore = ('results',) if str(left.get('cmd', '')).startswith('/debug stop') else ()
                kind = typed_mismatch(left, right, ignore)
        if kind:
            rows.append({
                'position': position,
                'kind': kind,
                'signature': failure_signature(kind, left, right, module),
                'vanilla': left,
                'rust': right,
            })
    return rows


class _DdminBudget(Exception):
    pass


def ddmin(items, test):
    """Zeller's delta debugger: return a 1-minimal subsequence that still fails `test`."""
    items = list(items)
    if not items:
        return items
    n = 2
    while len(items) >= 2:
        chunks = [items[i::n] for i in range(n) if items[i::n]]
        reduced = False
        for chunk in chunks:
            if len(chunk) < len(items) and test(chunk):
                items = chunk
                n = max(2, n - 1)
                reduced = True
                break
        if not reduced:
            if n >= len(items):
                break
            n = min(len(items), n * 2)
    changed = True
    while changed and len(items) > 1:
        changed = False
        for index in range(len(items)):
            candidate = items[:index] + items[index + 1:]
            if test(candidate):
                items = candidate
                changed = True
                break
    return items


def _probe_ops(cluster, subset):
    """Original-order subsequence: unrecorded dependencies stay where they are."""
    original = cluster['ops']
    kept = {id(op) for op in subset}
    return [op for op in original if not _recorded(op) or id(op) in kept]


def minimize_cluster(cluster, runner, signature, max_runs=24):
    """Shrink to a verified original-order subsequence that reproduces `signature`; never a budget hit."""
    original = list(cluster['ops'])
    recorded = _recorded_ops(cluster)
    if len(recorded) < 2 or not signature:
        return original, 0, False, False
    target = frozenset(tuple(item) for item in signature)
    calls = 0

    def reproduces(ops):
        nonlocal calls
        if calls >= max_runs:
            raise _DdminBudget
        calls += 1
        probe = dict(cluster)
        probe['ops'] = original if ops is None else ops
        try:
            return target <= runner(probe)
        except SystemExit:
            return False

    # The full case must reproduce standalone first; otherwise no reduction is evidence.
    try:
        if not reproduces(None):
            return original, calls, False, False
    except _DdminBudget:
        return original, calls, False, False

    def test(subset):
        return reproduces(_probe_ops(cluster, subset))

    try:
        reduced = ddmin(recorded, test)
    except _DdminBudget:
        return original, calls, False, False
    minimized = _probe_ops(cluster, reduced)
    try:
        verified = reproduces(minimized)
    except _DdminBudget:
        return original, calls, False, False
    minimal = verified and len(_recorded_ops({'ops': minimized})) < len(recorded)
    return minimized, calls, minimal, verified


def verify_non_noop(cluster, labels, records):
    """Flag a tick plot whose records show no observable state movement."""
    ops = cluster.get('ops') or []
    kind = cluster.get('kind')
    advances = kind in ('random_tick', 'ai_tick') or any(op['op'] == 'tick' for op in ops)
    if not advances:
        return {'suspect': False, 'changed': [], 'advances': False,
                'reason': 'not a tick/state plot'}
    pairs = {}
    for label, record in zip(labels, records):
        if label.startswith('before') or label.endswith('-before') or label.endswith('_before'):
            side = 'before'
        elif (label.startswith('after') or label.endswith('-after') or label.endswith('_after')
              or re.search(r'[-_]after(?:-\d+)?$', label)):
            side = 'after'
        else:
            side = None
        if not side:
            continue
        key = re.sub(r'^(?:before|after)[-_]?', '', label)
        key = re.sub(r'[-_](?:before|after)(?:-\d+)?$', '', key)
        key = re.sub(r'-\d+$', '', key)
        # Typed equality: int-vs-float and -0.0-vs-0.0 are different states.
        pairs.setdefault(key, {})[side] = _json_exact(
            [record.get('messages'), record.get('results'),
             record.get('components'), record.get('state')])
    changed = sorted(key for key, sides in pairs.items()
                     if sides.get('before') is not None and sides.get('after') is not None
                     and sides['before'] != sides['after'])
    if kind == 'random_tick':
        for label, record in zip(labels, records):
            match = re.search(r'outcome-(\d+)', label)
            results = record.get('results') or []
            if match and results and results[0] and results[0][0]:
                if int(match.group(1)) > 0:
                    changed.append(f'random_tick:age>{match.group(1)}')
                break
    if changed:
        return {'suspect': False, 'changed': changed, 'advances': True,
                'reason': 'observable state moved'}
    compared = [key for key, sides in pairs.items() if 'before' in sides and 'after' in sides]
    if compared or kind == 'random_tick':
        return {'suspect': True, 'changed': [], 'advances': True,
                'reason': 'all before/after observations equal'}
    return {'suspect': bool(advances), 'changed': [], 'advances': advances,
            'reason': 'ticking plot has no before/after assertions'}


def check_isolation(cluster):
    """Reject unsupported random_tick and a seed placed after a random draw."""
    cid = cluster.get('id')
    ops = cluster.get('ops') or []
    if cluster.get('kind') == 'random_tick' or any(op.get('op') == 'random_tick' for op in ops):
        raise SystemExit(f'mega-harness: {cid} uses random_tick, which the standalone runner '
                         'and oracles do not execute yet')
    seeds = [index for index, op in enumerate(ops) if op.get('op') == 'sync_randoms']
    if seeds:
        for index, op in enumerate(ops[:seeds[0]]):
            if op.get('op') in RANDOM_DRAW_OPS:
                raise SystemExit(f'mega-harness: {cid} seeds randoms at op {seeds[0]} after a '
                                 f'{op["op"]} draw at op {index}; the draw stays unseeded')


def validate_matrix(clusters):
    """Every selected case is uniquely named and carries a recorded witness of its own."""
    seen_plots, seen_ids = {}, set()
    for cluster in clusters:
        cid = cluster.get('id')
        if not isinstance(cid, str) or not cid:
            raise SystemExit(f'mega-harness: cluster without a string id: {cluster!r}')
        if cid in RESERVED_GROUP_IDS:
            raise SystemExit(f'mega-harness: group id {cid!r} is reserved by the driver')
        if cid in seen_ids:
            raise SystemExit(f'mega-harness: duplicate group id {cid!r}')
        seen_ids.add(cid)
        if not isinstance(cluster.get('plot'), int) or cluster['plot'] < 0:
            raise SystemExit(f'mega-harness: {cid} has no non-negative integer plot')
        if cluster['plot'] in seen_plots:
            raise SystemExit(f'mega-harness: plots collide: {seen_plots[cluster["plot"]]} and '
                             f'{cid} both use plot {cluster["plot"]}')
        seen_plots[cluster['plot']] = cid
        if not _recorded_ops(cluster):
            raise SystemExit(f'mega-harness: {cid} has no recorded op; an empty case cannot witness a verdict')
        check_isolation(cluster)


def write_repro(cluster, path, root=None, args=()):
    """Write a standalone wrapper carrying the flags the failing run used."""
    root = Path(root or ROOT)
    payload = {'domain': cluster.get('domain', 'turbo'), 'clusters': [dict(cluster)]}
    argv = ['--inline', json.dumps(payload, ensure_ascii=False), *args]
    text = f'''#!/usr/bin/env python3
"""Auto-isolated minimal repro generated by mega_harness_driver.py."""
import sys
from pathlib import Path
ROOT = {str(root)!r}
sys.path.insert(0, ROOT)
from tools import mega_harness_driver as m
ARGS = {argv!r}
if __name__ == '__main__':
    m.main(ARGS + sys.argv[1:])
'''
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding='utf-8')
    path.chmod(0o755)


def _unique_dir(base: Path, prefix: str) -> Path:
    base.mkdir(parents=True, exist_ok=True)
    return Path(tempfile.mkdtemp(prefix=prefix, dir=base)).resolve()


def _prepare_work(base: Path, work_dir, domain: str) -> Path:
    if work_dir is None:
        return _unique_dir(base / '.local' / 'turbo', f'{domain}-')
    work = Path(work_dir).expanduser().resolve()
    if work.exists():
        if any(work.iterdir()):
            raise SystemExit(f'mega-harness: work directory is not empty: {work} '
                             '(pass a fresh path so same-second runs cannot collide)')
    else:
        work.mkdir(parents=True)
    return work


def _atomic_write(path, text):
    """Replace a live file in one step so a reader never sees a truncated rewrite."""
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    handle = tempfile.NamedTemporaryFile('w', encoding='utf-8', dir=str(path.parent),
                                         prefix=f'.{path.name}.', delete=False)
    try:
        with handle:
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(handle.name, path)
    except BaseException:
        try:
            os.unlink(handle.name)
        except OSError:
            pass
        raise


def _run_process(command, cwd, env, timeout):
    """Run a child under process_tree so its descendants and scratch dirs end with it."""
    with tempfile.TemporaryFile('w+b') as out, tempfile.TemporaryFile('w+b') as err:
        process = process_tree.popen(command, cwd=cwd, env=env, stdout=out, stderr=err)
        deadline = None if timeout is None else time.monotonic() + timeout
        timed_out = False
        while not process_tree.ended(process):
            if deadline is not None and time.monotonic() >= deadline:
                process_tree.kill(process)
                process.wait()
                process_tree.ended(process)
                timed_out = True
                break
            time.sleep(0.05)
        out.seek(0)
        err.seek(0)
        return SimpleNamespace(returncode=process.returncode,
                               stdout=out.read().decode('utf-8', 'replace'),
                               stderr=err.read().decode('utf-8', 'replace'),
                               timed_out=timed_out)


def _run_runner(base: Path, groups_path: Path, binary: Path, run_dir: Path, timeout, limit=500):
    run_dir.mkdir(parents=True, exist_ok=True)
    command = [sys.executable, str(base / 'tools' / 'test_command_exec_parity.py'),
               '--groups-file', str(groups_path), '--binary', str(binary),
               '--work-dir', str(run_dir), '--limit', str(limit)]
    env = dict(os.environ)
    env['CARGO_TARGET_DIR'] = str(parity_paths.cargo_target(base))
    proc = _run_process(command, str(base), env, timeout)
    log = proc.stdout + '\n---stderr---\n' + proc.stderr
    _atomic_write(run_dir / 'driver.log', log)
    if proc.timed_out:
        raise SystemExit(f'mega-harness: command runner timed out after {timeout}s; see '
                         f'{run_dir / "driver.log"}\n{_tail(log)}')
    report_path = run_dir / 'report.json'
    if not report_path.is_file():
        raise SystemExit(f'mega-harness: command runner exited {proc.returncode} before writing '
                         f'{report_path}:\n{_tail(log)}')
    if proc.returncode not in (0, 1):
        raise SystemExit(f'mega-harness: command runner failed ({proc.returncode}); see '
                         f'{run_dir / "driver.log"}\n{_tail(log)}')
    return proc, log


def _tail(text, lines=15):
    return '\n'.join(text.strip().splitlines()[-lines:])


def _read_jsonl(path):
    return [json.loads(line) for line in path.read_text(encoding='utf-8').splitlines() if line.strip()]


def _group_spans(report):
    spans, offset = [], 0
    for group in report.get('groups', ()):
        count = group.get('commands', 0)
        spans.append((group.get('group'), offset, offset + count))
        offset += count
    return spans, offset


def _signature_set(result):
    row = result['results'][0]
    return frozenset(tuple(item) for item in row.get('signatures', ()))


def run_matrix(matrix, binary=None, work_dir=None, only=None, include_quarantined=False,
               isolate=True, keep_work=False, timeout=3600, quiet=False, minimize=True,
               ddmin_max_runs=24, ddmin_timeout=None, verify_noop=False, write_last=True,
               root=None, capture_raw=False, shuffle_seed=None):
    clusters = list(matrix['clusters'])
    if only:
        wanted = set(only)
        unknown = sorted(wanted - {c['id'] for c in clusters})
        if unknown:
            raise SystemExit(f'mega-harness: --only names unknown case(s): {", ".join(unknown)}')
        clusters = [c for c in clusters if c['id'] in wanted]
    quarantine_path = _quarantine_file(root)
    quarantined = set(quarantine_ids(quarantine_path))
    skipped = [c['id'] for c in clusters if c['id'] in quarantined]
    if not include_quarantined:
        clusters = [c for c in clusters if c['id'] not in quarantined]
    if not clusters:
        raise SystemExit('mega-harness: no clusters selected')
    validate_matrix(clusters)
    if shuffle_seed is not None:
        import random
        random.Random(shuffle_seed).shuffle(clusters)

    base = _root(root)
    domain = matrix.get('domain', 'turbo')
    stamp = time.strftime('%Y%m%d-%H%M%S')
    work = _prepare_work(base, work_dir, domain)
    groups_path = work / 'groups.json'
    plots = [c['plot'] for c in clusters]
    objectives = _scoreboard_objectives(clusters)
    preamble_ops = preamble(plots)
    group_ops = {PREAMBLE_GROUP: preamble_ops}
    groups = [[PREAMBLE_GROUP, preamble_ops]]
    for cluster in clusters:
        ops = reset_ops(objectives) + cluster['ops']
        group_ops[cluster['id']] = ops
        groups.append([cluster['id'], ops])
    groups_path.write_text(json.dumps(groups, ensure_ascii=False), encoding='utf-8')

    binary = Path(binary or parity_paths.binary(base))
    if not binary.is_file():
        raise SystemExit(f'mega-harness: Sunrise binary not found: {binary} '
                         '(pass --binary or set TURBO_BINARY)')
    provenance = parity_paths.provenance(base)
    binary = binary.resolve()
    provenance['binary_override'] = (provenance['binary_override']
                                     or binary != Path(provenance['binary']))
    provenance['binary'] = str(binary)
    provenance['binary_sha256'] = parity_paths.cached_digest(binary)
    started = time.time()
    if not quiet:
        print(f'mega-harness: {len(clusters)} clusters, work={work}', flush=True)
    run_dir = work / 'run'
    proc, log = _run_runner(base, groups_path, binary, run_dir, timeout)
    elapsed = time.time() - started
    report = json.loads((run_dir / 'report.json').read_text(encoding='utf-8'))
    vanilla = _read_jsonl(run_dir / 'vanilla.jsonl')
    native = _read_jsonl(run_dir / 'rust.jsonl')
    spans, spanned = _group_spans(report)
    if spanned != len(vanilla):
        raise SystemExit(f'mega-harness: report groups cover {spanned} records, transcripts have '
                         f'{len(vanilla)}; refusing to attribute mismatches by guess')
    by_id = {cluster['id']: cluster for cluster in clusters}
    by_cluster = {c['id']: {'cluster': c['id'], 'label': c.get('label'), 'kind': c.get('kind'),
                            'plot': c['plot'], 'records': 0, 'mismatches': [], 'signatures': [],
                            'raw': []} for c in clusters}
    recorded_ops = [None] * len(vanilla)
    preamble_row = {'group': PREAMBLE_GROUP, 'records': 0, 'mismatches': []}
    unattributed = []
    for span_name, lo, hi in spans:
        if span_name in by_id:
            by_cluster[span_name]['records'] = hi - lo
        elif span_name == PREAMBLE_GROUP:
            preamble_row['records'] = hi - lo
        else:
            continue
        recorded = [op for op in group_ops.get(span_name, ()) if _recorded(op)]
        if len(recorded) != hi - lo:
            raise SystemExit(f'mega-harness: group {span_name!r} records {len(recorded)} ops but '
                             f'the runner recorded {hi - lo}; refusing to attribute by guess')
        for offset, op in enumerate(recorded):
            recorded_ops[lo + offset] = op
    comparator = runner_module(base)
    mismatches = strict_mismatches(vanilla, native, recorded_ops, comparator)
    if len(mismatches) < report.get('mismatches'):
        raise SystemExit(f'mega-harness: strict recount found {len(mismatches)} mismatches but the '
                         f'command runner reported {report.get("mismatches")}; verdicts disagree')
    for mismatch in mismatches:
        position = mismatch['position']
        target = next(((name, lo, hi) for name, lo, hi in spans if lo <= position < hi), None)
        if target is None:
            unattributed.append({'position': position, 'cmd': mismatch['vanilla'].get('cmd'),
                                 'kind': mismatch['kind']})
            continue
        name, lo, hi = target
        if name == PREAMBLE_GROUP:
            preamble_row['mismatches'].append({
                'label': f'preamble[{position - lo}]', 'kind': mismatch['kind'],
                'vanilla': mismatch['vanilla'], 'rust': mismatch['rust'],
                'diff': diff_fields(mismatch['vanilla'], mismatch['rust'])})
            continue
        cluster = by_id.get(name)
        if cluster is None:
            unattributed.append({'position': position, 'group': name, 'kind': mismatch['kind']})
            continue
        labels = _label_map(cluster)
        index = position - lo
        row = by_cluster[name]
        row['signatures'].append(mismatch['signature'])
        row['mismatches'].append({
            'label': labels[index] if 0 <= index < len(labels) else f'record-{index}',
            'kind': mismatch['kind'],
            'vanilla': mismatch['vanilla'],
            'rust': mismatch['rust'],
            'diff': diff_fields(mismatch['vanilla'], mismatch['rust']),
        })
    if capture_raw:
        for span_name, lo, hi in spans:
            row = by_cluster.get(span_name)
            if row is not None:
                row['raw'] = {'labels': _label_map(by_id[span_name]),
                              'vanilla': vanilla[lo:hi], 'rust': native[lo:hi]}
    if verify_noop:
        for span_name, lo, hi in spans:
            cluster = by_id.get(span_name)
            if cluster is None:
                continue
            by_cluster[span_name]['noop'] = verify_non_noop(
                cluster, _label_map(cluster), vanilla[lo:hi])
    failed = [row for row in by_cluster.values() if row['mismatches']]
    noop_suspects = [row['cluster'] for row in by_cluster.values()
                     if (row.get('noop') or {}).get('suspect')]
    repros, repro_unverified = [], []

    def ddmin_runner(probe):
        scratch = _unique_dir(work / 'ddmin', 'probe-')
        try:
            probe_result = run_matrix(
                {'domain': 'ddmin', 'clusters': [probe]}, binary=binary, work_dir=scratch,
                include_quarantined=True, isolate=False, keep_work=False,
                timeout=ddmin_timeout or timeout, quiet=True, minimize=False,
                verify_noop=False, write_last=False, root=base)
            return _signature_set(probe_result)
        except SystemExit as error:
            # A broken probe is not a reproduction; keep the batch's other failures reporting.
            with (work / 'ddmin-errors.log').open('a', encoding='utf-8') as log:
                log.write(f'{probe.get("id")}: {error}\n')
            return frozenset()
        finally:
            shutil.rmtree(scratch, ignore_errors=True)

    if failed and isolate:
        for row in failed:
            cluster = by_id[row['cluster']]
            if minimize:
                minimized, runs, minimal, verified = minimize_cluster(
                    cluster, ddmin_runner, row['signatures'], ddmin_max_runs)
            else:
                minimized, runs, minimal, verified = list(cluster['ops']), 0, False, False
            row['original_commands'] = len(_recorded_ops(cluster))
            row['minimized_commands'] = len(_recorded_ops({'ops': minimized}))
            row['ddmin_runs'] = runs
            row['minimal'] = minimal
            reduced = dict(cluster)
            reduced['ops'] = minimized
            path = work / 'repro' / f'repro_turbo_{_slug(row["cluster"])}.py'
            flags = ['--no-isolate', '--no-ddmin']
            if include_quarantined:
                flags.append('--include-quarantined')
            write_repro(reduced, path, root=base, args=flags)
            attempted = str(path.relative_to(work))
            code, repro_log, same_signature = _verify_repro(
                path, binary, base, work, timeout, row['signatures'])
            row['repro_verified'] = code == 1 and same_signature
            row['repro_exit'] = code
            row['repro_signature_matches'] = same_signature
            if row['repro_verified']:
                row['repro'] = attempted
                repros.append(attempted)
            else:
                # A wrapper that does not reproduce its own failing case is not emitted.
                path.unlink(missing_ok=True)
                row['repro'] = None
                repro_unverified.append({'cluster': row['cluster'], 'repro': attempted,
                                         'exit': code, 'signature_matches': same_signature,
                                         'log': _tail(repro_log)})
    result = {
        'schema': 2, 'domain': domain, 'generated': stamp, 'binary': str(binary),
        'provenance': provenance, 'isolation_contract': ISOLATION_CONTRACT,
        'wall_seconds': round(elapsed, 2), 'clusters': len(clusters),
        'seconds_per_cluster': round(elapsed / len(clusters), 3),
        'records': report.get('commands', 0),
        'passed': report.get('commands', 0) - len(mismatches),
        'failed_clusters': [row['cluster'] for row in failed],
        'preamble': preamble_row,
        'unattributed': unattributed,
        'quarantined_skipped': skipped,
        'verify_non_noop': bool(verify_noop),
        'noop_suspects': noop_suspects,
        'results': list(by_cluster.values()),
        'repros': repros,
        'repro_unverified': repro_unverified,
        'work_dir': str(work),
        'report': str(run_dir / 'report.json'),
        'runner_exit': proc.returncode,
    }
    text = json.dumps(result, indent=2) + '\n'
    _atomic_write(work / 'turbo-report.json', text)
    if write_last:
        last = (base / '.local' / 'turbo' / 'turbo-last.json') if root else LAST_RUN
        _atomic_write(last, text)
    if not quiet:
        print(f'mega-harness: {result["passed"]}/{result["records"]} records match; '
              f'{len(failed)}/{len(clusters)} clusters diverge; '
              f'{result["wall_seconds"]}s ({result["seconds_per_cluster"]}s/cluster)', flush=True)
        shown = 0
        for row in failed:
            print(f'  FAIL {row["cluster"]}: {len(row["mismatches"])} record(s) '
                  f'[{row.get("original_commands", "?")} -> {row.get("minimized_commands", "?")} cmds, '
                  f'{row.get("ddmin_runs", 0)} ddmin runs, minimal={row.get("minimal")}, '
                  f'verified={row.get("repro_verified")}] -> {row.get("repro")}', flush=True)
            for mismatch in row['mismatches']:
                for line in mismatch.get('diff', [])[:20]:
                    print(f'    {row["cluster"]}:{mismatch["label"]} | {line}', flush=True)
                shown += 1
                if shown >= 40:
                    break
        for mismatch in preamble_row['mismatches']:
            print(f'  PREAMBLE FAIL {mismatch["label"]} [{mismatch["kind"]}]', flush=True)
            for line in mismatch.get('diff', [])[:10]:
                print(f'    {line}', flush=True)
        if noop_suspects:
            print(f'  NOOP_SUSPECT {len(noop_suspects)}: ' + ', '.join(noop_suspects), flush=True)
        for row in repro_unverified:
            print(f'  REPRO NOT VERIFIED {row["cluster"]}: exit {row["exit"]}', flush=True)
    if not keep_work:
        shutil.rmtree(work / 'run' / 'vanilla', ignore_errors=True)
        shutil.rmtree(work / 'run' / 'rust', ignore_errors=True)
    return result


def _verify_repro(path, binary, base, work, timeout, signature):
    """Run the emitted wrapper and require only its own signatures, with a clean preamble."""
    run_dir = _unique_dir(work / 'repro-runs', 'verify-')
    env = dict(os.environ)
    env['CARGO_TARGET_DIR'] = str(parity_paths.cargo_target(base))
    proc = _run_process([sys.executable, str(path), '--binary', str(binary),
                         '--work-dir', str(run_dir)], str(base), env, timeout)
    log = proc.stdout + '\n---stderr---\n' + proc.stderr
    if proc.timed_out:
        return 124, log + f'\n---timeout after {timeout}s---', False
    expected = [list(item) for item in signature]
    verified = False
    report_path = run_dir / 'turbo-report.json'
    if report_path.is_file():
        try:
            report = json.loads(report_path.read_text(encoding='utf-8'))
        except (OSError, ValueError):
            report = None
        if isinstance(report, dict):
            rows = report.get('results') or []
            produced = [row.get('signatures') or [] for row in rows]
            preamble = report.get('preamble') or {}
            verified = (len(produced) == 1 and produced[0] == expected
                        and not preamble.get('mismatches')
                        and not report.get('unattributed'))
    return proc.returncode, log, verified


def case_run_failed(result):
    return bool(result['failed_clusters'] or result['preamble']['mismatches']
                or result['unattributed'] or result['repro_unverified'])


def run_failed(result):
    return case_run_failed(result) or bool(result.get('noop_suspects'))


def order_differences(left_raw, right_raw, cluster, module):
    """Compare one cluster's raw records across two runs with the strict comparator."""
    differences = []
    labels = left_raw.get('labels') or []
    recorded_ops = _recorded_ops(cluster)
    for side in ('vanilla', 'rust'):
        left = left_raw.get(side) or []
        right = right_raw.get(side) or []
        if len(left) != len(right):
            differences.append({'cluster': cluster['id'], 'engine': side,
                                'reason': f'record count {len(left)} != {len(right)}'})
            continue
        for row in strict_mismatches(left, right, recorded_ops, module):
            position = row['position']
            differences.append({'cluster': cluster['id'], 'engine': side,
                                'label': labels[position] if position < len(labels)
                                else f'record-{position}', 'kind': row['kind']})
    return differences


def _run_verdict(result):
    return {'failed_clusters': result['failed_clusters'],
            'preamble_mismatches': len(result['preamble']['mismatches']),
            'unattributed': len(result['unattributed']),
            'repro_unverified': len(result['repro_unverified']),
            'records': result['records']}


def _changed_shuffle_seed(ids, seed):
    """A seed whose shuffle changes the order; a reversed run must not silently replay forward."""
    import random
    if len(ids) <= 1:
        return seed
    start = 0 if seed is None else seed
    for candidate in range(start, start + max(8, len(ids) * 2)):
        order = list(ids)
        random.Random(candidate).shuffle(order)
        if order != list(ids):
            return candidate
    raise SystemExit('mega-harness: no shuffle seed changes the case order')


def check_order_independence(matrix, binary=None, root=None, work_dir=None, timeout=3600,
                             quiet=False, shuffle_seed=None):
    """Run a batch forward and reversed; both runs must pass and every raw record must match strictly."""
    base = _root(root)
    work = _prepare_work(base, work_dir, 'order')
    ids = [cluster['id'] for cluster in matrix['clusters']]
    seed = _changed_shuffle_seed(ids, shuffle_seed)
    forwards = run_matrix(matrix, binary=binary, root=base, work_dir=work / 'forward',
                          include_quarantined=True, isolate=False, keep_work=True,
                          timeout=timeout, quiet=True, minimize=False, verify_noop=False,
                          write_last=False, capture_raw=True)
    backwards = run_matrix(matrix, binary=binary, root=base, work_dir=work / 'reverse',
                           include_quarantined=True, isolate=False, keep_work=True,
                           timeout=timeout, quiet=True, minimize=False, verify_noop=False,
                           write_last=False, capture_raw=True, shuffle_seed=seed)
    module = runner_module(base)
    by_id = {cluster['id']: cluster for cluster in matrix['clusters']}
    differences, clusters, records, missing = [], 0, 0, []
    reverse_rows = {row['cluster']: row for row in backwards['results']}
    forward_order = [row['cluster'] for row in forwards['results']]
    reverse_order = [row['cluster'] for row in backwards['results']]
    missing_cases = [cid for cid in ids if cid not in forward_order or cid not in reverse_order]
    for row in forwards['results']:
        other = reverse_rows.get(row['cluster'])
        clusters += 1
        if other is None:
            differences.append({'cluster': row['cluster'], 'reason': 'missing in reversed run'})
            continue
        labels = row.get('raw', {}).get('labels') or []
        other_labels = other.get('raw', {}).get('labels') or []
        if not labels or not other_labels:
            missing.append(row['cluster'])
        records += len(labels)
        differences.extend(order_differences(row.get('raw', {}) or {},
                                             other.get('raw', {}) or {},
                                             by_id[row['cluster']], module))
    permutation_changed = len(ids) <= 1 or reverse_order != forward_order
    forward_ok = not case_run_failed(forwards)
    reverse_ok = not case_run_failed(backwards)
    report = {'schema': 2, 'work_dir': str(work), 'clusters': clusters, 'records': records,
              'identical': not differences, 'differences': differences,
              'missing_records': missing, 'missing_cases': missing_cases,
              'permutation_changed': permutation_changed,
              'shuffle_seed': seed, 'forward_ok': forward_ok, 'reverse_ok': reverse_ok,
              'forward': _run_verdict(forwards), 'reverse': _run_verdict(backwards),
              'comparison': 'strict typed per-record comparison; raw records kept under work dir'}
    report['ok'] = (report['identical'] and forward_ok and reverse_ok
                    and permutation_changed and not missing and not missing_cases)
    _atomic_write(work / 'order-independence.json', json.dumps(report, indent=2) + '\n')
    if not quiet:
        verdict = 'identical' if report['identical'] else f'{len(differences)} difference(s)'
        print(f'order-independence: {clusters} clusters, {records} records, {verdict}, '
              f'both runs pass={forward_ok and reverse_ok}, permutation changed={permutation_changed}')
        for row in differences[:20]:
            print(f'  DIFF {row}')
    return report


def load_quarantine_matrix(root=None):
    """Union every generated matrix so a quarantine id is found wherever it lives."""
    clusters, seen = [], set()
    for path in sorted((_root(root) / 'tools').glob('matrix_*.json')):
        try:
            data = json.loads(path.read_text(encoding='utf-8'))
        except (OSError, ValueError):
            continue
        for cluster in data.get('clusters', ()):
            if cluster['id'] not in seen:
                seen.add(cluster['id'])
                clusters.append(cluster)
    return {'domain': 'quarantine', 'clusters': clusters}


def _entry_repro(entry, base):
    raw = entry.get('repro')
    if not raw:
        return None
    path = Path(raw).expanduser()
    return (path if path.is_absolute() else (base / path)).resolve()


def _run_repro_witness(path, binary, base, work, timeout):
    """Run a named repro; return its exit, per-op signatures, log and report validity."""
    binary = Path(binary) if binary else parity_paths.binary(base)
    if not binary.is_file():
        raise SystemExit(f'mega-harness: Sunrise binary not found: {binary} '
                         '(pass --binary or set TURBO_BINARY)')
    run_dir = _unique_dir(work, 'repro-')
    env = dict(os.environ)
    env['CARGO_TARGET_DIR'] = str(parity_paths.cargo_target(base))
    proc = _run_process([sys.executable, str(path), '--binary', str(binary),
                         '--work-dir', str(run_dir)], str(base), env, timeout)
    log = proc.stdout + '\n---stderr---\n' + proc.stderr
    if proc.timed_out:
        return 124, [], log + f'\n---timeout after {timeout}s---', False, False
    signatures, report_valid, failed = [], False, False
    report_path = run_dir / 'turbo-report.json'
    if report_path.is_file():
        try:
            report = json.loads(report_path.read_text(encoding='utf-8'))
        except (OSError, ValueError):
            report = None
        if isinstance(report, dict) and isinstance(report.get('results'), list):
            rows = report['results']
            signatures = [list(signature) for row in rows
                          for signature in row.get('signatures', ())]
            preamble = report.get('preamble') or {}
            report_valid = (bool(rows) and not preamble.get('mismatches')
                            and not report.get('unattributed'))
            failed = bool(report.get('failed_clusters'))
    return proc.returncode, signatures, log, report_valid, failed


def _entry_witness(entry):
    raw = entry.get('signature') or entry.get('witness')
    if not raw:
        return set()
    if not isinstance(raw, list):
        raise SystemExit(f'mega-harness: malformed witness for {entry.get("id")}: {raw!r}')
    witness = set()
    for item in raw:
        if (not isinstance(item, list) or len(item) < 2
                or not all(isinstance(field, str) for field in item[:2]) or not item[1]):
            raise SystemExit(f'mega-harness: malformed witness for {entry.get("id")}: {item!r}')
        witness.add(tuple(item))
    return witness


def recheck_quarantine(matrix=None, binary=None, root=None, auto_unquarantine=False,
                       work_dir=None, timeout=3600, quiet=False, **kwargs):
    """Re-run each quarantined case alone; promote only a case with a structured witness that no longer reproduces."""
    path = _quarantine_file(root) if root else QUARANTINE
    raw = _raw_quarantine(path)
    entries = quarantine_entries(path)
    source = matrix or load_quarantine_matrix(root)
    by_id = {cluster['id']: cluster for cluster in source['clusters']}
    missing = [entry['id'] for entry in entries
               if not entry.get('repro') and entry['id'] not in by_id]
    missing_repros, missing_witness, incomplete_reports = [], [], []
    checked, fixed, still, noop = 0, [], [], []
    results = []
    base = _root(root)
    for entry in entries:
        work_base = Path(work_dir).expanduser().resolve() if work_dir else base / '.local' / 'turbo'
        repro = _entry_repro(entry, base)
        if repro is not None:
            checked += 1
            if not repro.is_file():
                missing_repros.append(entry['id'])
                continue
            code, signatures, log, report_valid, failed = _run_repro_witness(
                repro, binary, base, work_base, timeout)
            witness = _entry_witness(entry)
            produced = {tuple(signature) for signature in signatures}
            matched = bool(witness) and witness <= produced
            results.append({'cluster': entry['id'], 'repro': str(repro), 'exit': code,
                            'signatures': signatures, 'report_valid': report_valid,
                            'failed': failed, 'witness_matched': matched, 'log': _tail(log)})
            if not witness:
                missing_witness.append(entry['id'])
            elif not report_valid:
                incomplete_reports.append(entry['id'])
            elif matched or code != 0 or failed:
                still.append(entry['id'])
            else:
                fixed.append(entry['id'])
            continue
        cluster = by_id.get(entry['id'])
        if cluster is None:
            continue
        checked += 1
        case_work = _unique_dir(work_base, f'recheck-{_slug(entry["id"])}-')
        case = run_matrix({'domain': 'quarantine', 'clusters': [cluster]}, binary=binary,
                          work_dir=case_work, include_quarantined=True, isolate=False,
                          keep_work=True, timeout=timeout, quiet=True, minimize=False,
                          verify_noop=True, write_last=False, root=base)
        row = case['results'][0]
        results.append(row)
        observation = row.get('noop') or {}
        reproduces = bool(row['mismatches'])
        transition = (not observation.get('advances')) or bool(observation.get('changed'))
        if reproduces or case_run_failed(case):
            still.append(entry['id'])
        elif observation.get('suspect') or not transition:
            noop.append(entry['id'])
        else:
            fixed.append(entry['id'])
    report = {'schema': 3, 'checked': checked, 'fixed': fixed, 'still_failing': still,
              'noop_suspects': noop, 'missing_from_matrices': missing,
              'missing_repros': missing_repros, 'missing_witness': missing_witness,
              'incomplete_reports': incomplete_reports, 'results': results,
              'work_dir': str(Path(work_dir).expanduser().resolve()) if work_dir else None}
    report['ok'] = not (still or noop or missing or missing_repros
                        or missing_witness or incomplete_reports)
    report_path = RECHECK_REPORT if root is None else (
        _root(root) / '.local' / 'turbo' / 'quarantine-recheck.json')
    _atomic_write(report_path, json.dumps(report, indent=2) + '\n')
    if auto_unquarantine and fixed:
        promoted = set(fixed)
        remaining = [item for item in raw
                     if (item.get('id') if isinstance(item, dict) else item) not in promoted]
        _atomic_write(path, json.dumps(remaining, indent=2) + '\n')
    if not quiet:
        print(f'quarantine recheck: {len(still)} still fail, {len(noop)} no-op suspects, '
              f'{len(fixed)} verified fixed'
              + (f', {len(missing)} not in a matrix' if missing else '')
              + (f', {len(missing_repros)} repro missing' if missing_repros else '')
              + (f', {len(missing_witness)} witness missing' if missing_witness else '')
              + (f', {len(incomplete_reports)} report incomplete' if incomplete_reports else ''))
        for qid in fixed:
            print(f'  VERIFIED / READY TO PROMOTE {qid}')
        for qid in still:
            print(f'  still failing {qid}')
        for qid in noop:
            print(f'  no-op suspect {qid}')
        for qid in missing:
            print(f'  no matrix case {qid}')
        for qid in missing_repros:
            print(f'  repro file missing {qid}')
        for qid in missing_witness:
            print(f'  witness missing {qid}')
        for qid in incomplete_reports:
            print(f'  report incomplete {qid}')
        if auto_unquarantine and fixed:
            print(f'auto-unquarantined {len(fixed)} verified case(s)')
    return report


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--matrix', type=Path, help='matrix JSON from gen_parity_matrix.py')
    parser.add_argument('--inline', help='inline matrix JSON (used by generated repros)')
    parser.add_argument('--root', help='Sunrise checkout root (default: SUNRISE_ROOT, git root, or cwd)')
    parser.add_argument('--binary', type=Path)
    parser.add_argument('--work-dir', type=Path)
    parser.add_argument('--only')
    parser.add_argument('--include-quarantined', action='store_true')
    parser.add_argument('--no-isolate', action='store_true')
    parser.add_argument('--keep-work', action='store_true')
    parser.add_argument('--timeout', type=int, default=3600)
    parser.add_argument('--no-ddmin', action='store_true', help='do not shrink failing clusters')
    parser.add_argument('--ddmin-max-runs', type=int, default=24,
                        help='cap the re-runs used to minimize one failing plot')
    parser.add_argument('--ddmin-timeout', type=int, help='per-probe timeout during ddmin')
    parser.add_argument('--verify-non-noop', action='store_true',
                        help='flag tick plots whose output never changes state')
    parser.add_argument('--check-order-independence', action='store_true',
                        help='run the batch forward and reversed and compare raw records')
    parser.add_argument('--order-seed', type=int, help='permutation seed for the reversed run')
    parser.add_argument('--recheck-quarantine', action='store_true',
                        help='re-run every case in tools/quarantine.json')
    parser.add_argument('--auto-unquarantine', action='store_true',
                        help='remove verified fixed cases from tools/quarantine.json')
    args = parser.parse_args(argv)
    matrix = None
    if args.inline:
        matrix = json.loads(args.inline)
    elif args.matrix:
        matrix = json.loads(args.matrix.read_text(encoding='utf-8'))
    if args.recheck_quarantine:
        report = recheck_quarantine(matrix, binary=args.binary, root=args.root,
                                    auto_unquarantine=args.auto_unquarantine,
                                    work_dir=args.work_dir, timeout=args.timeout)
        raise SystemExit(0 if report['ok'] else 1)
    if matrix is None:
        raise SystemExit('mega-harness: --matrix or --inline is required')
    if args.check_order_independence:
        report = check_order_independence(matrix, binary=args.binary, root=args.root,
                                          work_dir=args.work_dir, timeout=args.timeout,
                                          shuffle_seed=args.order_seed)
        raise SystemExit(0 if report['ok'] else 1)
    only = [s for s in (args.only or '').split(',') if s]
    result = run_matrix(matrix, binary=args.binary, work_dir=args.work_dir, only=only,
                        include_quarantined=args.include_quarantined,
                        isolate=not args.no_isolate, keep_work=args.keep_work,
                        timeout=args.timeout, minimize=not args.no_ddmin,
                        ddmin_max_runs=args.ddmin_max_runs, ddmin_timeout=args.ddmin_timeout,
                        verify_noop=args.verify_non_noop, root=args.root)
    raise SystemExit(1 if run_failed(result) else 0)


if __name__ == '__main__':
    main()
