#!/usr/bin/env python3
"""Spatial mega-harness driver: many parity clusters in one JVM and Sunrise boot, each on its own plot; root precedence is --root, SUNRISE_ROOT, git top-level, cwd, and every run is one data-backed case under one process-tree supervisor and one parity- scratch directory."""
from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
from dataclasses import dataclass, field, replace
from pathlib import Path
import random
import re
import shutil
import sys
import tempfile
import time
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import file_lock, parity_case_executor, parity_paths, process_tree  # noqa: E402

SCHEMA = 3
SPACING = 16
PLOT_Y = 200
PLOT_SIZE = 16
MAX_FORCELOAD_CHUNKS = 256
MAX_BATCH_TICKS = 20
MAX_BATCH_TICK_TOTAL = 40
CONTROL_PLOT = -1
PREAMBLE_GROUP = '__preamble__'
BATCHABLE = 'batchable'
UNRESTRICTED = 'unrestricted'
ISOLATION_CLASSES = (BATCHABLE, UNRESTRICTED)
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

# Commands that write global state and therefore keep a fixture out of a shared batch.
GLOBAL_WRITE = re.compile(
    r'^/(?:gamerule|time|weather|difficulty|worldborder|forceload|tick|kill|gamemode|'
    r'scoreboard|defaultgamemode|setworldspawn|spawnpoint)\b')
WRITE_COMMAND = re.compile(r'^/(?:fill|setblock|clone|place|summon|tp|teleport)\b')
COORDINATE = re.compile(r'^[-+]?(?:\d+(?:\.\d*)?|\.\d+)$')

PREAMBLE_CHECKS = (
    # (command, label, expected result or None) recorded after the unrecorded setting.
    ('/gamerule spawn_mobs', 'check-spawn_mobs', 0),
    ('/gamerule mob_drops', 'check-mob_drops', 0),
    ('/gamerule entity_drops', 'check-entity_drops', 0),
    ('/gamerule advance_time', 'check-advance-time', 0),
    ('/gamerule advance_weather', 'check-advance-weather', 0),
    ('/gamerule spawn_wandering_traders', 'check-spawn_wandering_traders', 0),
    ('/gamerule spawn_patrols', 'check-spawn-patrols', 0),
    ('/gamerule spawn_phantoms', 'check-spawn_phantoms', 0),
    ('/gamerule spawn_wardens', 'check-spawn_wardens', 0),
    ('/gamerule show_advancement_messages', 'check-show-advancement-messages', 0),
    ('/gamerule random_tick_speed', 'check-random_tick_speed', 0),
    ('/gamerule fire_spread_radius_around_player', 'check-fire-spread-radius', 0),
    ('/difficulty', 'check-difficulty', 2),
    # 26.3 has no daytime element: query absolute time and require the 1000 ticks /time set installs.
    ('/time query time', 'check-time', 1000),
    ('/weather clear 1t', 'check-weather', 1),
)

ISOLATION_CONTRACT = {
    'batchable': ['plot-relative writes inside the 16x16 plot', 'no global writes',
                  'its own sync_randoms before any draw', 'bounded tick effects',
                  'declared postconditions present at use'],
    'shared': ['world_seed', 'gametime_base', 'random_sequences'],
    'reset_before_each_cluster': ['gamerules', 'time', 'weather', 'difficulty',
                                  'scoreboard', 'worldborder', 'tick_state',
                                  'owner_gamemode', 'owner_position', 'entities'],
    'per_plot': ['terrain', 'walls', 'forceload_ticket'],
    'rng': 'batchable cases seed their own randoms; unrestricted cases get a fresh world',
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


def plot_bounds(index: int):
    """Absolute box a batchable case may write inside: floor through air, one 16x16 chunk."""
    x, y, z = plot_origin(index)
    return (x, y - 1, z, x + PLOT_SIZE - 1, y + 4, z + PLOT_SIZE - 1)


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


def _label(op):
    if op['op'] in ('tick', 'random_tick'):
        return f'#{op["op"]}'
    return op.get('label') or op.get('cmd') or f'#{op["op"]}'


def _label_map(case):
    return [_label(op) for op in case['ops'] if _recorded(op)]


def assign_op_ids(case_id, ops):
    """Stable `<case>/<label>` ids, with `#n` only when a label repeats in the full case."""
    counts = {}
    ids = []
    for op in ops:
        base = str(_label(op))
        seen = counts.get(base, 0) + 1
        counts[base] = seen
        ids.append(f'{case_id}/{base}' if seen == 1 else f'{case_id}/{base}#{seen}')
    return ids


def _wire_op(op):
    return {key: value for key, value in op.items() if not key.startswith('__')}


def wire_ops(ops):
    return [_wire_op(op) for op in ops]


def wire_groups(groups):
    return [[name, wire_ops(ops)] for name, ops in groups]


def public_case(case):
    """A case as data: ops without internal ids plus the explicit stable id list."""
    return {'id': case['id'], 'label': case.get('label'), 'kind': case.get('kind'),
            'plot': case['plot'], 'isolation': case['isolation'],
            'postconditions': list(case.get('postconditions') or ()),
            'ops': wire_ops(case['ops']), 'op_ids': list(case['op_ids'])}


def prepare_case(cluster):
    """Attach one stable id per recorded op and classify the case's isolation."""
    cid = cluster.get('id')
    if not isinstance(cid, str) or not cid:
        raise SystemExit(f'mega-harness: cluster without a string id: {cluster!r}')
    ops = [dict(op) for op in cluster.get('ops') or ()]
    positions = [index for index, op in enumerate(ops) if _recorded(op)]
    provided = cluster.get('op_ids')
    if provided is not None:
        if not isinstance(provided, list) or len(provided) != len(positions):
            raise SystemExit(f'mega-harness: {cid} carries {len(provided) if isinstance(provided, list) else 0} '
                             f'op ids for {len(positions)} recorded ops')
        ids = [str(value) for value in provided]
    else:
        ids = assign_op_ids(cid, [ops[index] for index in positions])
    for position, op_id in zip(positions, ids):
        ops[position]['__id'] = op_id
    case = dict(cluster)
    case['ops'] = ops
    case['op_ids'] = ids
    case['isolation'] = classify_case(case)
    return case


def _recorded_ops(case):
    return [op for op in case['ops'] if _recorded(op)]


def subgroup(case, subset):
    """A case with only `subset`'s recorded ops kept; ids stay attached to their own op."""
    kept = {id(op) for op in subset}
    ops = [op for op in case['ops'] if not _recorded(op) or id(op) in kept]
    reduced = dict(case)
    reduced['ops'] = ops
    reduced['op_ids'] = [op['__id'] for op in ops if _recorded(op)]
    return reduced


def _command_coordinates(command):
    """Absolute coordinate triples a write command names, as (x, y, z) tuples."""
    tokens = command.split()
    if not tokens:
        return []
    name = tokens[0].lstrip('/')
    triples = []
    if name in ('fill', 'setblock', 'clone'):
        count = {'fill': 2, 'setblock': 1, 'clone': 3}[name]
        for start in range(1, 1 + count * 3, 3):
            if len(tokens) > start + 2:
                triples.append(tuple(tokens[start:start + 3]))
    elif name in ('place',):
        start = 3 if len(tokens) > 3 and tokens[1] == 'block' else 1
        if len(tokens) > start + 2:
            triples.append(tuple(tokens[start:start + 3]))
    elif name in ('tp', 'teleport'):
        start = 2
        if len(tokens) > start + 2:
            triples.append(tuple(tokens[start:start + 3]))
    elif name == 'summon':
        start = 2
        if len(tokens) > start + 2:
            triples.append(tuple(tokens[start:start + 3]))
    elif name == 'execute':
        if 'block' in tokens:
            start = tokens.index('block') + 1
            if len(tokens) > start + 2:
                triples.append(tuple(tokens[start:start + 3]))
    return triples


def _coordinate_problem(command, bounds):
    left, bottom, back, right, top, front = bounds
    for triple in _command_coordinates(command):
        for axis, value in zip(('x', 'y', 'z'), triple):
            if not COORDINATE.fullmatch(value):
                return f'{axis} coordinate {value!r} is relative or malformed'
        x, y, z = (float(value) for value in triple)
        if not (left <= x <= right and bottom <= y <= top and back <= z <= front):
            return f'write ({triple[0]}, {triple[1]}, {triple[2]}) leaves the plot {bounds}'
    return None


def check_isolation(case):
    """Reject random_tick and a seed placed after a draw; the runner executes neither yet."""
    cid = case.get('id')
    ops = case.get('ops') or []
    if case.get('kind') == 'random_tick' or any(op.get('op') == 'random_tick' for op in ops):
        raise SystemExit(f'mega-harness: {cid} uses random_tick, which the standalone runner '
                         'and oracles do not execute yet')
    seeds = [index for index, op in enumerate(ops) if op.get('op') == 'sync_randoms']
    if seeds:
        for index, op in enumerate(ops[:seeds[0]]):
            if op.get('op') in RANDOM_DRAW_OPS:
                raise SystemExit(f'mega-harness: {cid} seeds randoms at op {seeds[0]} after a '
                                 f'{op["op"]} draw at op {index}; the draw stays unseeded')


def batchable_problems(case):
    """Reasons a case cannot share a batch; an empty list means it is plot-relative and bounded."""
    problems = []
    cid = case.get('id')
    ops = case.get('ops') or []
    try:
        check_isolation(case)
    except SystemExit as error:
        problems.append(str(error))
    ticks = 0
    seeded = False
    for index, op in enumerate(ops):
        if op.get('op') == 'sync_randoms':
            seeded = True
        if op.get('op') in RANDOM_DRAW_OPS and not seeded:
            problems.append(f'{cid} draws randoms at op {index} before its own sync_randoms')
        if op.get('op') == 'tick':
            count = int(op.get('n', 1))
            ticks += count
            if count > MAX_BATCH_TICKS:
                problems.append(f'{cid} ticks {count} > {MAX_BATCH_TICKS} in one op')
        if op.get('op') != 'cmd':
            continue
        command = str(op.get('cmd', ''))
        if GLOBAL_WRITE.match(command):
            problems.append(f'{cid} writes global state: {command}')
            continue
        if WRITE_COMMAND.match(command):
            problem = _coordinate_problem(command, plot_bounds(case.get('plot', 0)))
            if problem:
                problems.append(f'{cid}: {problem}: {command}')
    if ticks > MAX_BATCH_TICK_TOTAL:
        problems.append(f'{cid} ticks {ticks} > {MAX_BATCH_TICK_TOTAL} in total')
    postconditions = case.get('postconditions') or ()
    if postconditions:
        recorded = {str(_label(op)): op for op in ops if _recorded(op)}
        for item in postconditions:
            label = item.get('label') if isinstance(item, dict) else item
            op = recorded.get(str(label))
            if op is None:
                problems.append(f'{cid} declares missing postcondition {label!r}')
            elif not any(key in op for key in ('expect_result', 'expect_values', 'expect_state')):
                problems.append(f'{cid} postcondition {label!r} has no expected value')
    return problems


def classify_case(case):
    """`batchable` only when validated; a case claiming it and failing is refused."""
    claimed = case.get('isolation')
    if claimed is not None and claimed not in ISOLATION_CLASSES:
        raise SystemExit(f'mega-harness: {case.get("id")} has unknown isolation class {claimed!r}')
    if claimed == UNRESTRICTED:
        return UNRESTRICTED
    problems = batchable_problems(case)
    if problems:
        if claimed == BATCHABLE:
            raise SystemExit(f'mega-harness: {case.get("id")} claims batchable but fails '
                             f'validation: {problems[0]}')
        return UNRESTRICTED
    return BATCHABLE


def validate_matrix(clusters):
    """Every selected case is uniquely named, carries a recorded witness and has a valid class."""
    seen_plots, seen_ids, prepared = {}, set(), []
    for cluster in clusters:
        case = prepare_case(cluster)
        cid = case['id']
        if cid in RESERVED_GROUP_IDS:
            raise SystemExit(f'mega-harness: group id {cid!r} is reserved by the driver')
        if cid in seen_ids:
            raise SystemExit(f'mega-harness: duplicate group id {cid!r}')
        seen_ids.add(cid)
        if not isinstance(case.get('plot'), int) or case['plot'] < 0:
            raise SystemExit(f'mega-harness: {cid} has no non-negative integer plot')
        if case['isolation'] == BATCHABLE:
            if case['plot'] in seen_plots:
                raise SystemExit(f'mega-harness: plots collide: {seen_plots[case["plot"]]} and '
                                 f'{cid} both use plot {case["plot"]}')
            seen_plots[case['plot']] = cid
        if not _recorded_ops(case):
            raise SystemExit(f'mega-harness: {cid} has no recorded op; an empty case cannot '
                             'witness a verdict')
        prepared.append(case)
    return prepared


# ---------------------------------------------------------------------------------------------------------------------
# One comparator projection and one failure predicate, shared by every phase.
# ---------------------------------------------------------------------------------------------------------------------

PROJECTION_FIELDS = ('cmd', 'messages', 'components', 'results', 'state')


def comparator_projection(record):
    """The fields every phase compares: command, feedback, components, results and state."""
    return {field: record.get(field) for field in PROJECTION_FIELDS}


def _json_exact(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True)


def compare_projection(vanilla, rust, op=None, module=None):
    """The one comparator: a mismatch kind or None, typed where the runner is not."""
    module = module or runner_module()
    left, right = comparator_projection(vanilla), comparator_projection(rust)
    comparison = (op or {}).get('comparison')
    kind = module.compare(left, right, comparison)
    if kind is None and comparison is None:
        # The runner's /debug stop exemption only covers results; components and state stay exact.
        ignore = ('results',) if str(left.get('cmd', '')).startswith('/debug stop') else ()
        for field in ('components', 'results', 'state'):
            if field not in ignore and _json_exact(left.get(field)) != _json_exact(right.get(field)):
                return field
    return kind


def failure_signature(kind, vanilla, rust, module=None, op_id=None):
    """The same-failure key: stable op id, kind, command and both engines' strict feedback."""
    module = module or runner_module()
    extras = json.dumps([vanilla.get('components'), vanilla.get('results'), vanilla.get('state')],
                        sort_keys=True)
    other = json.dumps([rust.get('components'), rust.get('results'), rust.get('state')],
                       sort_keys=True)
    return [str(op_id or ''), kind, str(vanilla.get('cmd', '')), module.masked(vanilla),
            module.masked(rust), extras, other]


def strict_mismatches(vanilla, rust, ops, module=None):
    """Every position where the runner's strict contract differs, with a stable signature."""
    if len(vanilla) != len(rust):
        raise ValueError(f'record count differs: vanilla {len(vanilla)} rust {len(rust)}')
    module = module or runner_module()
    rows = []
    for position, (left, right) in enumerate(zip(vanilla, rust)):
        op = ops[position] if position < len(ops) else {}
        if left.get('cmd') != right.get('cmd'):
            kind = 'command'
        else:
            kind = compare_projection(left, right, op, module)
        if kind:
            op_id = (op or {}).get('__id')
            rows.append({
                'position': position,
                'op_id': op_id,
                'kind': kind,
                'signature': failure_signature(kind, left, right, module, op_id),
                'vanilla': left,
                'rust': right,
            })
    return rows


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


# ---------------------------------------------------------------------------------------------------------------------
# One typed result, consumed by baseline, ddmin, final verification and quarantine recheck.
# ---------------------------------------------------------------------------------------------------------------------

@dataclass(frozen=True)
class Observation:
    op_id: str
    vanilla: dict
    rust: dict
    kind: str | None = None


@dataclass
class CaseResult:
    case: str
    isolation: str
    op_ids: tuple[str, ...]
    observations: tuple[Observation, ...]
    mismatches: tuple[dict, ...]
    setup_mismatches: tuple[dict, ...]
    setup_clean: bool
    prerequisites: tuple[dict, ...] = field(default_factory=tuple)
    witness: dict = field(default_factory=dict)
    exit_code: int | None = None
    error: str | None = None

    @property
    def signatures(self):
        return frozenset(tuple(row['signature']) for row in self.mismatches)

    def as_dict(self, case=None):
        labels = {}
        if case is not None:
            labels = {op['__id']: _label(op) for op in _recorded_ops(case)}
        return {
            'cluster': self.case,
            'isolation': self.isolation,
            'op_ids': list(self.op_ids),
            'observations': [{'op_id': item.op_id, 'label': labels.get(item.op_id),
                              'kind': item.kind, 'vanilla': item.vanilla, 'rust': item.rust}
                             for item in self.observations],
            'records': len(self.observations),
            'mismatches': [{'label': labels.get(row.get('op_id')), 'op_id': row.get('op_id'),
                            'kind': row['kind'], 'signature': row['signature'],
                            'vanilla': row['vanilla'], 'rust': row['rust'],
                            'diff': diff_fields(row['vanilla'], row['rust'])}
                           for row in self.mismatches],
            'signatures': [list(signature) for signature in sorted(self.signatures)],
            'setup_clean': self.setup_clean,
            'setup_mismatches': len(self.setup_mismatches),
            'prerequisites': list(self.prerequisites),
            'witness': self.witness,
            'exit': self.exit_code,
            'error': self.error,
        }


def case_failed(result):
    """The one failure predicate: an error, a case/prerequisite mismatch or an unclean setup."""
    return bool(result.error or result.mismatches or result.prerequisites
                or result.setup_mismatches or not result.setup_clean)


def prerequisite_failures(case, observations):
    """Positive observations the fixture promised in vanilla: expect_result, light and require_any."""
    failures = []
    observed = {}
    for op, item in zip(_recorded_ops(case), observations):
        record = item.vanilla if isinstance(item, Observation) else item
        label = _label(op)
        results = record.get('results') or []
        value = results[0][0] if results and isinstance(results[0], list) and results[0] else None
        observed[label] = value
        expected = op.get('expect_result')
        if expected is not None and value is not bool(expected):
            failures.append({'label': label, 'reason': f'expected result {expected}',
                             'observed': value})
        light = op.get('expect_light')
        if light is not None:
            levels = [row[1] for row in record.get('results') or ()
                      if isinstance(row, list) and len(row) == 2]
            if (len(levels) != len(light)
                    or any(want is not None and got != want
                           for want, got in zip(light, levels))):
                failures.append({'label': label, 'reason': f'expected light {light}',
                                 'observed': record.get('results')})
    required = case.get('require_any') or ()
    if required and not any(observed.get(label) is True for label in required):
        failures.append({'label': ', '.join(required),
                         'reason': 'missing intended vanilla transition', 'observed': False})
    return failures


def build_case_result(case, observations, mismatches, setup_mismatches, setup_clean, exit_code):
    labels = _label_map(case)
    witness = verify_non_noop(case, labels, [item.vanilla for item in observations])
    return CaseResult(
        case=case['id'], isolation=case['isolation'], op_ids=tuple(case['op_ids']),
        observations=tuple(observations), mismatches=tuple(mismatches),
        setup_mismatches=tuple(setup_mismatches), setup_clean=setup_clean,
        prerequisites=tuple(prerequisite_failures(case, observations)),
        witness=witness, exit_code=exit_code)


def verify_non_noop(case, labels, records):
    """Flag a tick plot whose records show no observable state movement."""
    ops = case.get('ops') or []
    kind = case.get('kind')
    advances = kind in ('random_tick', 'ai_tick') or any(op['op'] == 'tick' for op in ops)
    if not advances:
        return {'suspect': False, 'changed': [], 'advances': False,
                'reason': 'not a tick/state plot'}
    commands = {_label(op): op.get('cmd') for op in ops if _recorded(op)}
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
        pairs.setdefault(key, {})[side] = (
            [record.get('messages'), record.get('results'),
             record.get('components'), record.get('state')],
            commands.get(label))

    def moved(sides):
        (left, left_cmd), (right, right_cmd) = sides['before'], sides['after']
        if _json_exact(left) != _json_exact(right):
            return True
        # Two exclusive state predicates that both pass prove the state changed.
        return bool(left_cmd and right_cmd and left_cmd != right_cmd
                    and left[1] == right[1] == [[True, 1]])
    changed = sorted(key for key, sides in pairs.items()
                     if sides.get('before') is not None and sides.get('after') is not None
                     and moved(sides))
    if kind == 'random_tick':
        # Compare real state: an outcome is movement unless it is a declared no-change baseline.
        baseline = set(case.get('baseline') or ())
        for label, record in zip(labels, records):
            if not re.search(r'outcome-\d+$', label) or label in baseline:
                continue
            results = record.get('results') or []
            if results and results[0] and results[0][0]:
                changed.append(f'random_tick:{label}')
    if changed:
        return {'suspect': False, 'changed': changed, 'advances': True,
                'reason': 'observable state moved'}
    compared = [key for key, sides in pairs.items() if 'before' in sides and 'after' in sides]
    if compared or kind == 'random_tick':
        return {'suspect': True, 'changed': [], 'advances': True,
                'reason': 'all before/after observations equal'}
    return {'suspect': bool(advances), 'changed': [], 'advances': advances,
            'reason': 'ticking plot has no before/after assertions'}


# ---------------------------------------------------------------------------------------------------------------------
# One executor and one supervisor: every run is data-backed and goes through parity_case_executor.py.
# ---------------------------------------------------------------------------------------------------------------------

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


def _read_jsonl(path):
    return [json.loads(line) for line in path.read_text(encoding='utf-8').splitlines()
            if line.strip()]


def _tail(text, lines=15):
    return '\n'.join(text.strip().splitlines()[-lines:])


@dataclass
class Execution:
    returncode: int
    log: str
    run_dir: Path
    report: dict
    vanilla: list
    rust: list


class Session:
    """One supervisor for every run: one private scratch directory and one process group per run."""

    def __init__(self, root, binary, timeout=3600, env=None):
        self.root = Path(root).resolve()
        self.binary = Path(binary).expanduser().resolve()
        self.timeout = timeout
        self.env = dict(env or os.environ)
        self.env['CARGO_TARGET_DIR'] = str(parity_paths.cargo_target(self.root))
        # Never a raw domain name: one private scratch directory for the whole session.
        self.scratch = Path(tempfile.mkdtemp(prefix='parity-'))
        self.runs = 0

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()

    def close(self):
        shutil.rmtree(self.scratch, ignore_errors=True)

    def _sequence(self):
        self.runs += 1
        return self.runs

    def execute(self, groups, case=None, args=None, provenance=None, timeout=None):
        """Write one case document and run it through the checked-in executor."""
        number = self._sequence()
        path = self.scratch / f'case-{number:04d}.json'
        payload = {'schema': parity_case_executor.SCHEMA, 'groups': wire_groups(groups),
                   'case': public_case(case) if case is not None else None,
                   'args': dict(args or {}), 'provenance': dict(provenance or {})}
        _atomic_write(path, json.dumps(payload, ensure_ascii=False, indent=2) + '\n')
        return self.execute_data(path, timeout=timeout)

    def execute_data(self, path, timeout=None):
        """Run one existing data document through the checked-in executor."""
        path = Path(path).resolve()
        number = self._sequence()
        run_dir = self.scratch / f'run-{number:04d}'
        run_dir.mkdir(parents=True, exist_ok=True)
        command = [sys.executable, str(self.root / 'tools' / 'parity_case_executor.py'),
                   str(path), '--binary', str(self.binary), '--work-dir', str(run_dir)]
        proc = _run_process(command, str(self.root), self.env, timeout or self.timeout)
        log = proc.stdout + '\n---stderr---\n' + proc.stderr
        _atomic_write(run_dir / 'driver.log', log)
        if proc.timed_out:
            raise SystemExit(f'mega-harness: executor timed out after {timeout or self.timeout}s; '
                             f'see {run_dir / "driver.log"}\n{_tail(log)}')
        report_path = run_dir / 'report.json'
        if not report_path.is_file():
            raise SystemExit(f'mega-harness: executor exited {proc.returncode} before writing '
                             f'{report_path}:\n{_tail(log)}')
        if proc.returncode not in (0, 1):
            raise SystemExit(f'mega-harness: executor failed ({proc.returncode}); see '
                             f'{run_dir / "driver.log"}\n{_tail(log)}')
        report = json.loads(report_path.read_text(encoding='utf-8'))
        return Execution(returncode=proc.returncode, log=log, run_dir=run_dir, report=report,
                         vanilla=_read_jsonl(run_dir / 'vanilla.jsonl'),
                         rust=_read_jsonl(run_dir / 'rust.jsonl'))


def batch_groups(cases):
    """The shared preamble plus one group per case; unrecorded reset ops stay before each case."""
    objectives = _scoreboard_objectives(cases)
    groups = [[PREAMBLE_GROUP, preamble([case['plot'] for case in cases])]]
    for case in cases:
        groups.append([case['id'], reset_ops(objectives) + case['ops']])
    return groups


def case_batches(cases):
    """One shared batch for validated batchable cases; a fresh world per unrestricted case."""
    batches = []
    batchable = [case for case in cases if case['isolation'] == BATCHABLE]
    if batchable:
        batches.append(batchable)
    batches.extend([case] for case in cases if case['isolation'] == UNRESTRICTED)
    return batches


def _group_spans(report):
    spans, offset = [], 0
    for group in report.get('groups', ()):
        count = group.get('commands', 0)
        spans.append((group.get('group'), offset, offset + count))
        offset += count
    return spans, offset


def build_case_results(execution, groups, cases, module=None):
    """Project one execution's records into the shared typed results."""
    spans, spanned = _group_spans(execution.report)
    if spanned != len(execution.vanilla):
        raise SystemExit(f'mega-harness: report groups cover {spanned} records, transcripts have '
                         f'{len(execution.vanilla)}; refusing to attribute mismatches by guess')
    if len(execution.rust) != len(execution.vanilla):
        raise SystemExit('mega-harness: vanilla and rust transcripts have different lengths')
    group_ops = {name: ops for name, ops in groups}
    by_case = {case['id']: case for case in cases}
    recorded_ops = [None] * spanned
    for name, lo, hi in spans:
        if name in by_case:
            recorded = _recorded_ops(by_case[name])
        elif name in group_ops:
            recorded = [op for op in group_ops[name] if _recorded(op)]
        else:
            continue
        if len(recorded) != hi - lo:
            raise SystemExit(f'mega-harness: group {name!r} records {len(recorded)} ops but '
                             f'the runner recorded {hi - lo}; refusing to attribute by guess')
        for offset, op in enumerate(recorded):
            recorded_ops[lo + offset] = op
    if any(op is None for op in recorded_ops):
        raise SystemExit('mega-harness: a recorded position has no attributed op')
    comparator = module or runner_module(_root())
    mismatches = strict_mismatches(execution.vanilla, execution.rust, recorded_ops, comparator)
    if len(mismatches) < execution.report.get('mismatches', 0):
        raise SystemExit(f'mega-harness: strict recount found {len(mismatches)} mismatches but '
                         f'the command runner reported {execution.report.get("mismatches")}; '
                         'verdicts disagree')
    per_case = {case['id']: [] for case in cases}
    setup_mismatches, unattributed = [], []
    for mismatch in mismatches:
        position = mismatch['position']
        target = next(((name, lo, hi) for name, lo, hi in spans if lo <= position < hi), None)
        if target is None:
            unattributed.append({'position': position, 'kind': mismatch['kind']})
            continue
        name = target[0]
        if name == PREAMBLE_GROUP:
            setup_mismatches.append(mismatch)
        elif name in per_case:
            per_case[name].append(mismatch)
        else:
            unattributed.append({'position': position, 'group': name, 'kind': mismatch['kind']})
    if unattributed:
        raise SystemExit(f'mega-harness: {len(unattributed)} record(s) have no case; '
                         'refusing to attribute by guess')
    setup_clean = not setup_mismatches
    results = []
    for case in cases:
        span = next(((lo, hi) for name, lo, hi in spans if name == case['id']), None)
        if span is None:
            raise SystemExit(f'mega-harness: the runner reported no records for {case["id"]}')
        rows = per_case[case['id']]
        kind_by_id = {row['op_id']: row['kind'] for row in rows}
        observations = []
        for offset, op in enumerate(_recorded_ops(case)):
            position = span[0] + offset
            observations.append(Observation(op['__id'], execution.vanilla[position],
                                            execution.rust[position], kind_by_id.get(op['__id'])))
        results.append(build_case_result(case, observations, rows, setup_mismatches,
                                         setup_clean, execution.returncode))
    return results


def run_cases(cases, session, provenance=None, timeout=None, args=None):
    """Execute batches and return one typed result per case, in the caller's order."""
    by_id = {}
    batches = case_batches(cases)
    module = runner_module(session.root)
    for batch in batches:
        groups = batch_groups(batch)
        execution = session.execute(groups, args=args, provenance=provenance, timeout=timeout)
        for result in build_case_results(execution, groups, batch, module):
            by_id[result.case] = result
    return [by_id[case['id']] for case in cases]


def execute_case(session, case, provenance=None, timeout=None):
    """One case in a fresh world through the same executor and result model."""
    groups = batch_groups([case])
    execution = session.execute(groups, case=case, provenance=provenance, timeout=timeout)
    return build_case_results(execution, groups, [case], runner_module(session.root))[0]


def execute_case_data(session, path, timeout=None):
    """Run a stored data repro through the executor and project its one case."""
    data = parity_case_executor.load(path)
    case = prepare_case(data.get('case') or {})
    execution = session.execute_data(path, timeout=timeout)
    return build_case_results(execution, data['groups'], [case],
                              runner_module(session.root))[0]


# ---------------------------------------------------------------------------------------------------------------------
# Minimisation and data-backed repros.
# ---------------------------------------------------------------------------------------------------------------------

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


def minimize_case(case, run_subset, target, max_runs=24):
    """Shrink to a verified original-order subsequence keeping the same stable signatures."""
    original = list(case['ops'])
    recorded = _recorded_ops(case)
    if len(recorded) < 2 or not target:
        return case, {'runs': 0, 'minimal': False, 'verified': False}
    wanted = frozenset(tuple(item) for item in target)
    required_labels = set(case.get('require_any') or ()) | set(case.get('baseline') or ())
    required = [op for op in recorded if _label(op) in required_labels]
    required_ids = {id(op) for op in required}
    optional = [op for op in recorded if id(op) not in required_ids]
    calls = 0

    def reproduces(subset):
        nonlocal calls
        if calls >= max_runs:
            raise _DdminBudget
        calls += 1
        probe = subgroup(case, subset) if subset is not None else case
        try:
            result = run_subset(probe)
        except SystemExit:
            return False
        if result is None or not case_failed(result):
            return False
        return wanted <= result.signatures

    try:
        if not reproduces(None):
            return case, {'runs': calls, 'minimal': False, 'verified': False}
    except _DdminBudget:
        return case, {'runs': calls, 'minimal': False, 'verified': False}

    def test(subset):
        return reproduces([*subset, *required])

    try:
        reduced = ddmin(optional, test)
    except _DdminBudget:
        return case, {'runs': calls, 'minimal': False, 'verified': False}
    minimized = subgroup(case, [*reduced, *required])
    try:
        verified = reproduces([*reduced, *required])
    except _DdminBudget:
        return case, {'runs': calls, 'minimal': False, 'verified': False}
    minimal = verified and len(_recorded_ops(minimized)) < len(recorded)
    return minimized, {'runs': calls, 'minimal': minimal, 'verified': verified}


def repro_payload(case, provenance=None, args=None):
    """A repro is data: the case, its groups, the runner args and where it came from."""
    return {'schema': parity_case_executor.SCHEMA, 'case': public_case(case),
            'groups': wire_groups(batch_groups([case])), 'args': dict(args or {'limit': 500}),
            'provenance': dict(provenance or {})}


def _unique_path(directory, stem, payload):
    """A collision-free `.json` path; identical payloads may share, distinct ones never do."""
    directory = Path(directory)
    directory.mkdir(parents=True, exist_ok=True)
    text = json.dumps(payload, ensure_ascii=False, indent=2, sort_keys=True) + '\n'
    digest = hashlib.sha256(text.encode('utf-8')).hexdigest()[:12]
    base = f'{stem}-{digest}'
    candidate = directory / f'{base}.json'
    number = 2
    while candidate.exists() and candidate.read_text(encoding='utf-8') != text:
        candidate = directory / f'{base}-{number}.json'
        number += 1
    return candidate, text


def write_repro(case, path, provenance=None, args=None):
    """Write a data-backed repro (never a Python wrapper) and return its path."""
    path = Path(path)
    if path.suffix != '.json':
        raise ValueError('a repro is JSON data, not an executable script')
    payload = repro_payload(case, provenance, args)
    path.parent.mkdir(parents=True, exist_ok=True)
    _atomic_write(path, json.dumps(payload, ensure_ascii=False, indent=2) + '\n')
    return path


def _materialise_repro(session, case, work, target, provenance):
    """Write, run and keep a repro only when its own run reproduces the target."""
    path, text = _unique_path(Path(work) / 'repro', f'repro-{_slug(case["id"])}',
                              repro_payload(case, provenance))
    _atomic_write(path, text)
    try:
        result = execute_case_data(session, path)
    except SystemExit:
        result = None
    if result is not None and target and target <= result.signatures and case_failed(result):
        return path, result
    path.unlink(missing_ok=True)
    return None, result


def choose_repro(session, case, target, work, provenance, minimize=True, max_runs=24,
                 probe_timeout=None):
    """Minimize when it verifies; otherwise keep the last verified repro from the full case."""
    full = execute_case(session, case, provenance=provenance, timeout=probe_timeout)
    full_ok = bool(target) and target <= full.signatures and case_failed(full)
    if not full_ok:
        return {'repro': None, 'verified': False, 'reduced': False,
                'runs': 0, 'minimal': False, 'full_result': full}
    chosen = case
    stats = {'runs': 0, 'minimal': False, 'verified': True}
    if minimize:
        def probe(probe_case):
            return execute_case(session, probe_case, provenance=provenance,
                                timeout=probe_timeout)
        chosen, stats = minimize_case(case, probe, target, max_runs=max_runs)
        if not stats['verified']:
            chosen = case
    path, result = _materialise_repro(session, chosen, work, target, provenance)
    reduced = chosen is not case and path is not None
    if path is None and chosen is not case:
        # The reduced artifact did not verify: preserve the full original case instead.
        path, result = _materialise_repro(session, case, work, target, provenance)
        reduced = False
    return {'repro': str(path) if path is not None else None,
            'verified': path is not None, 'reduced': reduced,
            'runs': stats['runs'], 'minimal': bool(stats['minimal']),
            'commands': len(_recorded_ops(chosen if reduced else case)),
            'full_result': full}


# ---------------------------------------------------------------------------------------------------------------------
# The batch run.
# ---------------------------------------------------------------------------------------------------------------------

def _prepare_work(base: Path, work_dir):
    if work_dir is None:
        directory = base / '.local' / 'turbo'
        directory.mkdir(parents=True, exist_ok=True)
        return Path(tempfile.mkdtemp(prefix='parity-', dir=directory)).resolve()
    work = Path(work_dir).expanduser().resolve()
    if work.exists():
        if any(work.iterdir()):
            raise SystemExit(f'mega-harness: work directory is not empty: {work} '
                             '(pass a fresh path so same-second runs cannot collide)')
    else:
        work.mkdir(parents=True)
    return work


def _binary_path(base, binary):
    if binary is not None:
        return Path(binary).expanduser().resolve()
    return parity_paths.binary(base)


def run_matrix(matrix, binary=None, work_dir=None, only=None, include_quarantined=False,
               keep_work=False, timeout=3600, quiet=False, minimize=True,
               ddmin_max_runs=24, ddmin_timeout=None, verify_noop=False, write_last=True,
               root=None, shuffle_seed=None):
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
    prepared = validate_matrix(clusters)
    try:
        from tools import gen_parity_matrix as gen
    except ImportError:
        gen = None
    if gen is not None:
        problems = gen.validate_matrix({'clusters': clusters})
        if problems:
            raise SystemExit('mega-harness: invalid matrix: ' + '; '.join(problems[:8]))
    for case in prepared:
        if case.get('kind') == 'random_tick' or any(
                op.get('op') == 'random_tick' for op in case['ops']):
            check_isolation(case)
    if shuffle_seed is not None:
        random.Random(shuffle_seed).shuffle(prepared)

    base = _root(root)
    domain = matrix.get('domain', 'turbo')
    stamp = time.strftime('%Y%m%d-%H%M%S')
    work = _prepare_work(base, work_dir)
    binary = _binary_path(base, binary)
    if not binary.is_file():
        raise SystemExit(f'mega-harness: Sunrise binary not found: {binary} '
                         '(pass --binary or set TURBO_BINARY)')
    provenance = parity_paths.provenance(base, binary)
    started = time.time()
    if not quiet:
        print(f'mega-harness: {len(prepared)} clusters, work={work}', flush=True)
    with Session(base, binary, timeout=timeout) as session:
        results = run_cases(prepared, session, provenance=provenance)
        elapsed = time.time() - started
        by_id = {case['id']: case for case in prepared}
        rows = []
        repros, repro_unverified = [], []
        for result in results:
            row = result.as_dict(by_id[result.case])
            rows.append(row)
        failed = [result for result in results if case_failed(result)]
        noop_suspects = [result.case for result in results
                         if result.witness.get('suspect') and verify_noop]
        for result in failed:
            case = by_id[result.case]
            target = result.signatures
            outcome = choose_repro(session, case, target, work, provenance,
                                   minimize=minimize, max_runs=ddmin_max_runs,
                                   probe_timeout=ddmin_timeout)
            row = next(row for row in rows if row['cluster'] == result.case)
            row['original_commands'] = len(_recorded_ops(case))
            row['minimized_commands'] = outcome['commands']
            row['ddmin_runs'] = outcome['runs']
            row['minimal'] = outcome['minimal']
            row['repro_verified'] = outcome['verified']
            row['repro_reduced'] = outcome['reduced']
            if outcome['repro']:
                try:
                    row['repro'] = str(Path(outcome['repro']).relative_to(work))
                except ValueError:
                    row['repro'] = outcome['repro']
                repros.append(row['repro'])
            else:
                row['repro'] = None
                repro_unverified.append({'cluster': result.case,
                                         'error': 'the full case did not reproduce standalone'})
        setup_rows = []
        seen = set()
        for result in results:
            for row in result.setup_mismatches:
                key = tuple(row['signature'])
                if key not in seen:
                    seen.add(key)
                    setup_rows.append({'label': f'preamble[{row["position"]}]',
                                       'kind': row['kind'], 'vanilla': row['vanilla'],
                                       'rust': row['rust'],
                                       'diff': diff_fields(row['vanilla'], row['rust'])})
    total_mismatches = sum(len(result.mismatches) for result in results)
    report_commands = sum(len(result.observations) for result in results)
    out = {
        'schema': SCHEMA, 'domain': domain, 'generated': stamp, 'binary': str(binary),
        'provenance': provenance, 'isolation_contract': ISOLATION_CONTRACT,
        'wall_seconds': round(elapsed, 2), 'clusters': len(prepared),
        'seconds_per_cluster': round(elapsed / len(prepared), 3),
        'records': report_commands,
        'passed': max(0, report_commands - total_mismatches),
        'failed_clusters': [result.case for result in failed],
        'prerequisite_failures': [{'cluster': result.case, **failure}
                                  for result in results for failure in result.prerequisites],
        'preamble': {'group': PREAMBLE_GROUP, 'records': 0, 'mismatches': setup_rows},
        'unattributed': [],
        'quarantined_skipped': skipped,
        'verify_non_noop': bool(verify_noop),
        'noop_suspects': noop_suspects,
        'isolation': {result.case: result.isolation for result in results},
        'results': rows,
        'repros': repros,
        'repro_unverified': repro_unverified,
        'work_dir': str(work),
        'runner_exit': 0 if not failed else 1,
    }
    text = json.dumps(out, indent=2) + '\n'
    _atomic_write(work / 'turbo-report.json', text)
    if write_last:
        last = (base / '.local' / 'turbo' / 'turbo-last.json') if root else LAST_RUN
        _atomic_write(last, text)
    if not quiet:
        print(f'mega-harness: {out["passed"]}/{out["records"]} records match; '
              f'{len(failed)}/{len(prepared)} clusters diverge; '
              f'{out["wall_seconds"]}s ({out["seconds_per_cluster"]}s/cluster)', flush=True)
        for row in rows:
            if row['mismatches']:
                print(f'  FAIL {row["cluster"]} [{row["isolation"]}]: '
                      f'{len(row["mismatches"])} record(s) [{row.get("original_commands", "?")} -> '
                      f'{row.get("minimized_commands", "?")} cmds, {row.get("ddmin_runs", 0)} ddmin '
                      f'runs, minimal={row.get("minimal")}, '
                      f'verified={row.get("repro_verified")}] -> {row.get("repro")}', flush=True)
                for mismatch in row['mismatches']:
                    for line in mismatch.get('diff', [])[:20]:
                        print(f'    {row["cluster"]}:{mismatch["label"]} | {line}', flush=True)
        for result in results:
            for failure in result.prerequisites:
                print(f'  PREREQUISITE {result.case}: {failure["reason"]}: '
                      f'{failure["label"]}', flush=True)
        for mismatch in setup_rows:
            print(f'  PREAMBLE FAIL {mismatch["label"]} [{mismatch["kind"]}]', flush=True)
            for line in mismatch.get('diff', [])[:10]:
                print(f'    {line}', flush=True)
        if noop_suspects:
            print(f'  NOOP_SUSPECT {len(noop_suspects)}: ' + ', '.join(noop_suspects), flush=True)
        for row in repro_unverified:
            print(f'  REPRO NOT VERIFIED {row["cluster"]}', flush=True)
    if not keep_work:
        for directory in work.iterdir():
            if directory.is_dir() and directory.name.startswith('run-'):
                shutil.rmtree(directory, ignore_errors=True)
    return out


def case_run_failed(result):
    return bool(result['failed_clusters'] or result['preamble']['mismatches']
                or result['unattributed'] or result['repro_unverified'])


def run_failed(result):
    return case_run_failed(result) or bool(result.get('noop_suspects'))


def order_differences(forward, reverse, case, module):
    """Compare one case's raw records across two runs by stable op id."""
    differences = []
    left = {item.op_id: item for item in forward.observations}
    right = {item.op_id: item for item in reverse.observations}
    ops = {op['__id']: op for op in _recorded_ops(case)}
    for op_id in sorted(set(left) | set(right)):
        if op_id not in left or op_id not in right:
            differences.append({'cluster': case['id'], 'op_id': op_id,
                                'reason': 'missing in one run'})
            continue
        for side in ('vanilla', 'rust'):
            rows = strict_mismatches([getattr(left[op_id], side)],
                                     [getattr(right[op_id], side)],
                                     [ops.get(op_id, {})], module)
            if rows:
                differences.append({'cluster': case['id'], 'op_id': op_id, 'engine': side,
                                    'kind': rows[0]['kind']})
    return differences


def _changed_shuffle_seed(ids, seed):
    """A seed whose shuffle changes the order; a reversed run must not silently replay forward."""
    if len(ids) <= 1:
        return seed
    start = 0 if seed is None else seed
    for candidate in range(start, start + max(8, len(ids) * 2)):
        order = list(ids)
        random.Random(candidate).shuffle(order)
        if order != list(ids):
            return candidate
    raise SystemExit('mega-harness: no shuffle seed changes the case order')


def _run_verdict(result):
    return {'failed_clusters': result['failed_clusters'],
            'preamble_mismatches': len(result['preamble']['mismatches']),
            'unattributed': len(result['unattributed']),
            'repro_unverified': len(result['repro_unverified']),
            'records': result['records']}


def check_order_independence(matrix, binary=None, root=None, work_dir=None, timeout=3600,
                             quiet=False, shuffle_seed=None):
    """Run forward and in a seeded permutation; compare every record by its stable op id."""
    base = _root(root)
    work = _prepare_work(base, work_dir)
    ids = [cluster['id'] for cluster in matrix['clusters']]
    seed = _changed_shuffle_seed(ids, shuffle_seed)
    forwards = run_matrix(matrix, binary=binary, root=base, work_dir=work / 'forward',
                          include_quarantined=True, keep_work=True, timeout=timeout,
                          quiet=True, minimize=False, verify_noop=False, write_last=False)
    backwards = run_matrix(matrix, binary=binary, root=base, work_dir=work / 'reverse',
                           include_quarantined=True, keep_work=True, timeout=timeout,
                           quiet=True, minimize=False, verify_noop=False, write_last=False,
                           shuffle_seed=seed)
    module = runner_module(base)
    prepared = {case['id']: case for case in validate_matrix(matrix['clusters'])}
    forward_rows = {row['cluster']: row for row in forwards['results']}
    reverse_rows = {row['cluster']: row for row in backwards['results']}
    forward_order = [row['cluster'] for row in forwards['results']]
    reverse_order = [row['cluster'] for row in backwards['results']]
    differences, clusters, records, missing, missing_cases = [], 0, 0, [], []
    for cid in ids:
        if cid not in forward_order or cid not in reverse_order:
            missing_cases.append(cid)
            continue
        clusters += 1
        differences.extend(order_differences(
            _observation_view(forward_rows[cid]), _observation_view(reverse_rows[cid]),
            prepared[cid], module))
        records += len(forward_rows[cid].get('observations') or ())
        if not forward_rows[cid].get('op_ids') or not reverse_rows[cid].get('op_ids'):
            missing.append(cid)
    permutation_changed = len(ids) <= 1 or reverse_order != forward_order
    forward_ok = not case_run_failed(forwards)
    reverse_ok = not case_run_failed(backwards)
    report = {'schema': SCHEMA, 'work_dir': str(work), 'clusters': clusters, 'records': records,
              'identical': not differences, 'differences': differences,
              'missing_records': missing, 'missing_cases': missing_cases,
              'permutation_changed': permutation_changed,
              'shuffle_seed': seed, 'forward_ok': forward_ok, 'reverse_ok': reverse_ok,
              'forward': _run_verdict(forwards), 'reverse': _run_verdict(backwards),
              'comparison': 'strict typed per-record comparison by stable op id'}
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


def _observation_view(row):
    return SimpleNamespace(observations=tuple(
        Observation(item['op_id'], item.get('vanilla') or {}, item.get('rust') or {},
                    item.get('kind'))
        for item in row.get('observations') or ()))


# ---------------------------------------------------------------------------------------------------------------------
# Quarantine: expected ids, clean setup, strict parity, a state witness, a lock and an atomic replace.
# ---------------------------------------------------------------------------------------------------------------------

def load_quarantine_matrix(root=None):
    """Union every generated matrix (generated location first) so an id is found wherever it lives."""
    clusters, seen = [], set()
    base = _root(root)
    directories = [base / '.local' / 'turbo', base / 'tools']
    for directory in directories:
        for path in sorted(directory.glob('matrix_*.json')):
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
    if path.suffix != '.json':
        raise SystemExit(f'mega-harness: {entry.get("id")} repro is not JSON data: {path}')
    return (path if path.is_absolute() else (base / path)).resolve()


def _entry_witness(entry):
    raw = entry.get('witness') or entry.get('signature')
    if not raw:
        return set()
    if not isinstance(raw, list):
        raise SystemExit(f'mega-harness: malformed witness for {entry.get("id")}: {raw!r}')
    witness = set()
    for item in raw:
        if (not isinstance(item, list) or len(item) < 3
                or not all(isinstance(field, str) for field in item[:2]) or not item[1]):
            raise SystemExit(f'mega-harness: malformed witness for {entry.get("id")}: {item!r}')
        witness.add(tuple(item))
    return witness


def _entry_observations(entry):
    raw = entry.get('observations') or entry.get('op_ids')
    if not raw:
        return None
    if not isinstance(raw, list) or not all(isinstance(item, str) and item for item in raw):
        raise SystemExit(f'mega-harness: malformed observations for {entry.get("id")}: {raw!r}')
    return set(raw)


def _entry_digest(entry):
    return hashlib.sha256(json.dumps(entry, sort_keys=True, ensure_ascii=False)
                          .encode('utf-8')).hexdigest()


@contextlib.contextmanager
def _quarantine_lock(path):
    lock_path = Path(path).with_name(Path(path).name + '.lock')
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    with open(lock_path, 'a+b') as handle:
        file_lock.lock(handle)
        yield


def _promote_locked(path, entry_id, expected_digest):
    """Re-read under the file lock, reject a stale entry, then replace atomically."""
    with _quarantine_lock(path):
        raw = _raw_quarantine(path)
        entries = quarantine_entries(path)
        current = next((entry for entry in entries if entry['id'] == entry_id), None)
        if current is None or _entry_digest(current) != expected_digest:
            return False
        remaining = [item for item in raw
                     if (item.get('id') if isinstance(item, dict) else item) != entry_id]
        try:
            _atomic_write(path, json.dumps(remaining, indent=2) + '\n')
        except OSError:
            return False
        return True


def recheck_quarantine(matrix=None, binary=None, root=None, auto_unquarantine=False,
                       work_dir=None, timeout=3600, quiet=False):
    """Re-run each quarantined case alone; promote only the four documented requirements."""
    path = _quarantine_file(root) if root else QUARANTINE
    with _quarantine_lock(path):
        entries = quarantine_entries(path)
    snapshots = {entry['id']: _entry_digest(entry) for entry in entries}
    source = matrix or load_quarantine_matrix(root)
    by_id = {cluster['id']: cluster for cluster in source['clusters']}
    missing, missing_repros, missing_witness, missing_ids = [], [], [], []
    id_mismatch, incomplete_reports, invalid_repros = [], [], []
    checked, fixed, still, mismatched, noop, stale = 0, [], [], [], [], []
    results = []
    base = _root(root)
    chosen_binary = _binary_path(base, binary)
    if not chosen_binary.is_file():
        raise SystemExit(f'mega-harness: Sunrise binary not found: {chosen_binary} '
                         '(pass --binary or set TURBO_BINARY)')
    provenance = parity_paths.provenance(base, chosen_binary)
    with Session(base, chosen_binary, timeout=timeout) as session:
        for entry in entries:
            repro = _entry_repro(entry, base)
            if repro is not None:
                if not repro.is_file():
                    missing_repros.append(entry['id'])
                    continue
                try:
                    data = parity_case_executor.load(repro)
                except SystemExit as error:
                    invalid_repros.append(entry['id'])
                    results.append({'cluster': entry['id'], 'repro': str(repro),
                                    'error': str(error)})
                    continue
                case = prepare_case(data.get('case') or {})
                if case.get('id') != entry['id']:
                    id_mismatch.append(entry['id'])
                    continue
            else:
                cluster = by_id.get(entry['id'])
                if cluster is None:
                    missing.append(entry['id'])
                    continue
                case = prepare_case(cluster)
            checked += 1
            try:
                if repro is not None:
                    result = execute_case_data(session, repro, timeout=timeout)
                else:
                    result = execute_case(session, case, provenance=provenance,
                                          timeout=timeout)
            except SystemExit as error:
                incomplete_reports.append(entry['id'])
                results.append({'cluster': entry['id'], 'error': str(error)})
                continue
            expected_case = entry.get('case') or entry['id']
            if expected_case != result.case:
                id_mismatch.append(entry['id'])
            expected_ids = _entry_observations(entry)
            if expected_ids is None:
                missing_ids.append(entry['id'])
            elif expected_ids != set(result.op_ids):
                id_mismatch.append(entry['id'])
            witness = _entry_witness(entry)
            if not witness:
                missing_witness.append(entry['id'])
            produced = result.signatures
            matched = bool(witness) and witness <= produced
            observation = result.witness
            state_ok = bool(observation.get('changed'))
            row = result.as_dict(case) | {'repro': str(repro) if repro else None,
                                          'witness_matched': matched}
            results.append(row)
            if result.setup_mismatches or not result.setup_clean:
                still.append(entry['id'])
            elif matched:
                still.append(entry['id'])
            elif case_failed(result):
                mismatched.append(entry['id'])
            elif expected_ids is None or expected_case != result.case:
                continue
            elif expected_ids != set(result.op_ids) or not witness:
                continue
            elif observation.get('suspect') or (observation.get('advances') and not state_ok):
                noop.append(entry['id'])
            elif state_ok:
                fixed.append(entry['id'])
            else:
                noop.append(entry['id'])
    if auto_unquarantine and fixed:
        promoted = []
        for entry_id in fixed:
            if _promote_locked(path, entry_id, snapshots.get(entry_id, '')):
                promoted.append(entry_id)
            else:
                stale.append(entry_id)
        fixed = promoted
    report = {'schema': 5, 'checked': checked, 'fixed': fixed, 'still_failing': still,
              'mismatched_failures': mismatched, 'noop_suspects': noop,
              'missing_from_matrices': missing, 'missing_repros': missing_repros,
              'invalid_repros': invalid_repros, 'missing_witness': missing_witness,
              'missing_observations': missing_ids, 'id_mismatch': id_mismatch,
              'incomplete_reports': incomplete_reports, 'stale_entries': stale,
              'results': results,
              'work_dir': str(Path(work_dir).expanduser().resolve()) if work_dir else None}
    report['ok'] = not (still or mismatched or noop or missing or missing_repros
                        or invalid_repros or missing_witness or missing_ids or id_mismatch
                        or incomplete_reports or stale)
    report_path = RECHECK_REPORT if root is None else (
        _root(root) / '.local' / 'turbo' / 'quarantine-recheck.json')
    _atomic_write(report_path, json.dumps(report, indent=2) + '\n')
    if not quiet:
        print(f'quarantine recheck: {len(still)} still fail, {len(noop)} no-op suspects, '
              f'{len(fixed)} verified fixed'
              + (f', {len(mismatched)} different failure' if mismatched else '')
              + (f', {len(missing)} not in a matrix' if missing else '')
              + (f', {len(missing_repros)} repro missing' if missing_repros else '')
              + (f', {len(missing_witness)} witness missing' if missing_witness else '')
              + (f', {len(missing_ids)} observation ids missing' if missing_ids else '')
              + (f', {len(id_mismatch)} id mismatch' if id_mismatch else '')
              + (f', {len(incomplete_reports)} report incomplete' if incomplete_reports else '')
              + (f', {len(stale)} stale' if stale else ''))
        for entry_id in fixed:
            print(f'  VERIFIED / READY TO PROMOTE {entry_id}')
        for entry_id in still:
            print(f'  still failing {entry_id}')
        for entry_id in mismatched:
            print(f'  different failure {entry_id}')
        for entry_id in noop:
            print(f'  no-op suspect {entry_id}')
        for entry_id in missing:
            print(f'  no matrix case {entry_id}')
        for entry_id in missing_repros:
            print(f'  repro file missing {entry_id}')
        for entry_id in missing_witness:
            print(f'  witness missing {entry_id}')
        for entry_id in missing_ids:
            print(f'  observation ids missing {entry_id}')
        for entry_id in id_mismatch:
            print(f'  id mismatch {entry_id}')
        for entry_id in incomplete_reports:
            print(f'  report incomplete {entry_id}')
        for entry_id in stale:
            print(f'  stale entry {entry_id}')
    return report


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--matrix', type=Path, help='matrix JSON from gen_parity_matrix.py')
    parser.add_argument('--inline', help='inline matrix JSON (used by data-backed repros)')
    parser.add_argument('--root',
                        help='Sunrise checkout root; precedence --root, SUNRISE_ROOT, git root, cwd')
    parser.add_argument('--binary', type=Path,
                        help='Sunrise binary; default TURBO_BINARY, then the checkout CARGO_TARGET_DIR')
    parser.add_argument('--work-dir', type=Path)
    parser.add_argument('--only')
    parser.add_argument('--include-quarantined', action='store_true')
    parser.add_argument('--keep-work', action='store_true')
    parser.add_argument('--timeout', type=int, default=3600)
    shrink = parser.add_mutually_exclusive_group()
    shrink.add_argument('--minimize', dest='minimize', action='store_true',
                        help='shrink a failing case to a verified stable-id subsequence (default)')
    shrink.add_argument('--no-minimize', '--no-ddmin', dest='minimize', action='store_false',
                        help='keep the full failing case instead of shrinking it')
    parser.set_defaults(minimize=True)
    parser.add_argument('--ddmin-max-runs', type=int, default=24,
                        help='cap the re-runs used to minimize one failing plot')
    parser.add_argument('--ddmin-timeout', type=int, help='per-probe timeout during minimization')
    parser.add_argument('--verify-non-noop', action='store_true',
                        help='flag tick plots whose output never changes state')
    parser.add_argument('--check-order-independence', action='store_true',
                        help='run forward and in a seeded permutation; compare stable-id records')
    parser.add_argument('--order-seed', type=int,
                        help='seed for the seeded permutation used by the reversed run')
    parser.add_argument('--recheck-quarantine', action='store_true',
                        help='re-run every case in tools/quarantine.json')
    parser.add_argument('--auto-unquarantine', action='store_true',
                        help='remove verified fixed cases from tools/quarantine.json under the lock')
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
                        keep_work=args.keep_work, timeout=args.timeout,
                        minimize=args.minimize, ddmin_max_runs=args.ddmin_max_runs,
                        ddmin_timeout=args.ddmin_timeout, verify_noop=args.verify_non_noop,
                        root=args.root)
    raise SystemExit(1 if run_failed(result) else 0)


if __name__ == '__main__':
    main()
