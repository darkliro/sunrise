#!/usr/bin/env python3
"""Spatial mega-harness driver: many parity clusters in one JVM + Sunrise boot.

The command-exec driver (tools/test_command_exec_parity.py) already runs a whole
script list inside a single Java oracle process and a single Sunrise process.
This driver turns that into a *factory*: it lays every cluster out on its own
disjoint plot of a flat, forceloaded map, emits one `--groups-file` run, and
maps every mismatching record back to `<cluster_id>:<label>`.

Plot layout (spacing 16, matching the command corpus' flat work area):

    plot(i) = (i * 16, 200, 0)
    floor   = stone at y=199 over x..x+15, z..z+15
    volume  = air y=200..203 over the same footprint
    walls   = barrier at y=200..202 on the four footprint edges (entity plots)

Usage:
    mega_harness_driver.py --matrix tools/matrix_blocks.json [--binary PATH]
                           [--work-dir DIR] [--only ID[,ID...]]
                           [--include-quarantined] [--no-isolate]
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import lab, parity_paths  # noqa: E402

SPACING = 16
PLOT_Y = 200
QUARANTINE = ROOT / 'tools' / 'quarantine.json'
RECHECK_REPORT = ROOT / '.local' / 'turbo' / 'quarantine-recheck.json'
LAST_RUN = ROOT / '.local' / 'turbo' / 'turbo-last.json'


def quarantine_entries(path=None):
    """Quarantine entries as dicts with id/reason/repro; accepts legacy string ids."""
    path = Path(path or QUARANTINE)
    if not path.exists():
        return []
    try:
        raw = json.loads(path.read_text(encoding='utf-8'))
    except (OSError, ValueError):
        return []
    out = []
    for item in raw:
        if isinstance(item, str):
            out.append({'id': item, 'reason': '', 'repro': ''})
        elif isinstance(item, dict) and item.get('id'):
            out.append({'id': item['id'], 'reason': item.get('reason', ''),
                        'repro': item.get('repro', '')})
    return out


def quarantine_ids(path=None):
    return [entry['id'] for entry in quarantine_entries(path)]
DEFAULT_BINARY = parity_paths.binary()


def plot_origin(index: int):
    return index * SPACING, PLOT_Y, 0


def cmd_ops(text, label, record=True, expect_result=None):
    op = {'op': 'cmd', 'cmd': text, 'label': label}
    if not record:
        op['record'] = False
    if expect_result is not None:
        op['expect_result'] = expect_result
    return op


def preamble(count: int, walls: bool = True):
    """Shared world state and one isolated stone plot per cluster."""
    ops = []
    setup = lambda text, label: ops.append(cmd_ops(text, label, record=False))
    for rule, value in [
        ('spawn_mobs', 'false'), ('mob_drops', 'false'), ('entity_drops', 'false'),
        ('advance_time', 'false'), ('advance_weather', 'false'),
        ('spawn_wandering_traders', 'false'), ('spawn_patrols', 'false'),
        ('spawn_phantoms', 'false'), ('spawn_wardens', 'false'),
        ('show_advancement_messages', 'false'), ('doFireTick', 'false'),
    ]:
        setup(f'/gamerule {rule} {value}', f'rule-{rule}')
    setup('/difficulty normal', 'difficulty')
    setup('/time set 1000', 'time')
    setup('/weather clear', 'weather')
    setup('/gamemode creative @s', 'owner-mode')
    setup('/kill @e[type=!player]', 'kill-leftovers')
    # One forceload request covers every plot chunk in the band z in [-1, 1].
    max_x = max(0, (count - 1) * SPACING) + SPACING - 1
    setup(f'/forceload add -16 -16 {max_x + 16} 16', 'forceload-band')
    control_x = count * SPACING
    setup(f'/forceload add {control_x} 0', 'control-force')
    setup(f'/fill {control_x} {PLOT_Y - 1} 0 {control_x + 15} {PLOT_Y - 1} 15 stone', 'control-floor')
    setup(f'/fill {control_x} {PLOT_Y} 0 {control_x + 15} {PLOT_Y + 4} 15 air', 'control-air')
    for i in range(count):
        x, y, z = plot_origin(i)
        setup(f'/fill {x} {y - 1} {z} {x + 15} {y - 1} {z + 15} stone', f'plot-{i}-floor')
        setup(f'/fill {x} {y} {z} {x + 15} {y + 4} {z + 15} air', f'plot-{i}-air')
        if walls:
            setup(f'/fill {x} {y} {z} {x + 15} {y + 2} {z} barrier', f'plot-{i}-wall-s')
            setup(f'/fill {x} {y} {z + 15} {x + 15} {y + 2} {z + 15} barrier', f'plot-{i}-wall-n')
            setup(f'/fill {x} {y} {z} {x} {y + 2} {z + 15} barrier', f'plot-{i}-wall-w')
            setup(f'/fill {x + 15} {y} {z} {x + 15} {y + 2} {z + 15} barrier', f'plot-{i}-wall-e')
        setup(f'/forceload add {x} {z}', f'plot-{i}-force')
    setup(f'/tp @s {control_x + 8}.5 {PLOT_Y + 1} 8.5 0 0', 'owner-position')
    ops.append({'op': 'settle', 'required_chunks': [[0, 0]]})
    ops.append({'op': 'tick', 'n': 2})
    setup('/kill @e[type=!player]', 'kill-after-settle')
    return ops


def _recorded(op):
    return (op['op'] == 'cmd' and op.get('record', True)) or (op['op'] in ('tick', 'random_tick') and op.get('record'))


def _slug(text):
    return re.sub(r'[^a-zA-Z0-9_.-]+', '_', text).strip('_')[:120]


def _positions(clusters):
    """[(cluster_id, label, global_record_start, end)] for mismatch attribution."""
    rows = []
    base = 0
    for cluster in clusters:
        start = base
        for op in cluster['ops']:
            if _recorded(op):
                base += 1
        rows.append((cluster['id'], start, base))
    return rows


def _label_map(cluster):
    out = []
    for op in cluster['ops']:
        if _recorded(op):
            if op['op'] == 'tick':
                out.append('#tick')
            elif op['op'] == 'random_tick':
                out.append('#random_tick')
            else:
                out.append(op.get('label') or op['cmd'])
    return out


_TYPED_NUMBER = re.compile(r'^(-?(?:\d+(?:\.\d*)?|\.\d+))(?:[bBsSlLfFdD])$')
_PLAIN_NUMBER = re.compile(r'^(-?(?:\d+(?:\.\d*)?|\.\d+))$')
_CHAT_SEGMENT_STYLE = re.compile(r'^#[0-9a-fA-F]{6}$')


def normalize_scalar(value):
    """Canonical scalar: NBT type suffixes and numeric formats collapse; booleans stay booleans."""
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
        match = _TYPED_NUMBER.match(text) or (_PLAIN_NUMBER.match(text) if _PLAIN_NUMBER.match(text) else None)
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
    """Strip chat style wrappers, sort mapping keys and normalise typed scalars."""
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
    """Concise one-line-per-field diff, e.g. ``messages[0][1]: vanilla=... rust=...``."""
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


def _fixed_ops(cluster):
    return [op for op in cluster['ops'] if not _recorded(op)]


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
    # Final 1-minimal pass: no single remaining command can be dropped.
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


def minimize_cluster(cluster, runner, max_runs=24):
    """Shrink the failing recorded commands; setup/summon/setblock ops are always preserved."""
    original = list(cluster['ops'])
    fixed = _fixed_ops(cluster)
    candidates = _recorded_ops(cluster)
    if len(candidates) < 2:
        return original, 0
    calls = 0

    def test(subset):
        nonlocal calls
        if calls >= max_runs:
            raise _DdminBudget
        calls += 1
        probe = dict(cluster)
        probe['ops'] = fixed + list(subset)
        return runner(probe)

    try:
        reduced = ddmin(candidates, test)
    except _DdminBudget:
        return original, calls
    order = {id(op): index for index, op in enumerate(original)}
    minimized = sorted(fixed + reduced, key=lambda op: order.get(id(op), 0))
    return minimized, calls


def verify_non_noop(cluster, labels, records):
    """Flag a tick plot whose vanilla records show no observable state movement."""
    ops = cluster.get('ops') or []
    kind = cluster.get('kind')
    advances = kind in ('random_tick', 'ai_tick') or any(op['op'] in ('tick', 'random_tick') for op in ops)
    if not advances:
        return {'suspect': False, 'changed': [], 'reason': 'not a tick/state plot'}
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
        pairs.setdefault(key, {})[side] = canonical({'messages': record.get('messages'),
                                                     'results': record.get('results')})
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
        return {'suspect': False, 'changed': changed, 'reason': 'observable state moved'}
    compared = [key for key, sides in pairs.items() if 'before' in sides and 'after' in sides]
    if compared or kind == 'random_tick':
        return {'suspect': True, 'changed': [], 'reason': 'all before/after observations equal'}
    return {'suspect': False, 'changed': [], 'reason': 'no before/after assertions to compare'}


def write_repro(cluster, preamble_ops, path):
    payload = {
        'domain': cluster.get('domain', 'turbo'),
        'clusters': [dict(cluster)],
    }
    text = f'''#!/usr/bin/env python3
"""Auto-isolated minimal repro for {cluster['id']}.

Generated by mega_harness_driver.py when the cluster diverged in a mega batch.
Run: python3 {path.name} [--binary PATH] [--work-dir DIR]
"""
import json, sys
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from tools import mega_harness_driver as m
MATRIX = {payload!r}
if __name__ == '__main__':
    m.main(['--inline', json.dumps(MATRIX)])
'''
    path.write_text(text, encoding='utf-8')
    path.chmod(0o755)


def run_matrix(matrix, binary=None, work_dir=None, only=None, include_quarantined=False,
               isolate=True, keep_work=False, timeout=3600, quiet=False, minimize=True,
               ddmin_max_runs=24, ddmin_timeout=None, verify_noop=False, write_last=True,
               root=None):
    clusters = list(matrix['clusters'])
    if only:
        wanted = set(only)
        clusters = [c for c in clusters if c['id'] in wanted]
    quarantined = set(quarantine_ids())
    skipped = [c['id'] for c in clusters if c['id'] in quarantined]
    if not include_quarantined:
        clusters = [c for c in clusters if c['id'] not in quarantined]
    if not clusters:
        raise SystemExit('mega-harness: no clusters selected')

    domain = matrix.get('domain', 'turbo')
    stamp = time.strftime('%Y%m%d-%H%M%S')
    work = Path(work_dir) if work_dir else lab.LOCAL / 'turbo' / f'{domain}-{stamp}'
    work.mkdir(parents=True, exist_ok=True)
    groups_path = work / 'groups.json'
    plot_count = max(c['plot'] for c in clusters) + 1
    groups = [['setup', preamble(plot_count)]]
    for cluster in clusters:
        groups.append([cluster['id'], cluster['ops']])
    groups_path.write_text(json.dumps(groups, ensure_ascii=False), encoding='utf-8')

    binary = Path(binary or os.environ.get('TURBO_BINARY') or parity_paths.binary(root))
    if not binary.exists():
        raise SystemExit(f'mega-harness: Sunrise binary not found: {binary} '
                         f'(pass --binary or set TURBO_BINARY)')
    command = [sys.executable, str(ROOT / 'tools' / 'test_command_exec_parity.py'),
               '--groups-file', str(groups_path), '--binary', str(binary),
               '--work-dir', str(work / 'run'), '--allow-gaps', '--limit', '500']
    env = dict(os.environ)
    env.setdefault('CARGO_TARGET_DIR', str(parity_paths.cargo_target(root)))
    started = time.time()
    if not quiet:
        print(f'mega-harness: {len(clusters)} clusters, work={work}', flush=True)
    proc = subprocess.run(command, cwd=str(ROOT), env=env, capture_output=True, text=True,
                          timeout=timeout)
    elapsed = time.time() - started
    (work / 'driver.log').write_text(proc.stdout + '\n---stderr---\n' + proc.stderr, encoding='utf-8')
    if proc.returncode not in (0, 1):
        raise SystemExit(f'mega-harness: driver failed ({proc.returncode}); see {work / "driver.log"}')
    run_dir = work / 'run'
    report = json.loads((run_dir / 'report.json').read_text(encoding='utf-8'))
    mismatches = [json.loads(line) for line in (run_dir / 'mismatches.jsonl').read_text(
        encoding='utf-8').splitlines() if line.strip()]
    # mismatches.jsonl has no record position; recompute it from the two transcripts.
    vanilla = [json.loads(line) for line in (run_dir / 'vanilla.jsonl').read_text(
        encoding='utf-8').splitlines() if line.strip()]
    native = [json.loads(line) for line in (run_dir / 'rust.jsonl').read_text(
        encoding='utf-8').splitlines() if line.strip()]
    assert len(vanilla) == len(native)
    spans = _positions(clusters)
    by_cluster = {c['id']: {'cluster': c['id'], 'label': c.get('label'), 'kind': c.get('kind'),
                            'records': 0, 'mismatches': []} for c in clusters}
    for cid, lo, hi in spans:
        by_cluster[cid]['records'] = hi - lo
    for position, (v, r) in enumerate(zip(vanilla, native)):
        if canonical(v) == canonical(r):
            continue
        # report.json groups already carry exact [lo, hi) spans; find the cluster.
        target = next(((cid, lo, hi) for cid, lo, hi in spans if lo <= position < hi), None)
        if target is None:
            continue
        cid, lo, hi = target
        cluster = next(c for c in clusters if c['id'] == cid)
        labels = _label_map(cluster)
        index = position - lo
        label = labels[index] if 0 <= index < len(labels) else f'record-{index}'
        mismatch = {'cmd': v['cmd'], 'kind': 'strict_record'}
        by_cluster[cid]['mismatches'].append({'label': label, 'cmd': mismatch['cmd'],
                                              'kind': mismatch.get('kind'),
                                              'vanilla': v,
                                              'rust': r,
                                              'diff': diff_fields(v, r)})
    if verify_noop:
        for cid, lo, hi in spans:
            cluster = next(c for c in clusters if c['id'] == cid)
            labels = _label_map(cluster)
            records = vanilla[lo:hi]
            by_cluster[cid]['noop'] = verify_non_noop(cluster, labels, records)
    failed = [row for row in by_cluster.values() if row['mismatches']]
    noop_suspects = [row['cluster'] for row in by_cluster.values()
                     if (row.get('noop') or {}).get('suspect')]
    repros = []

    def ddmin_runner(probe):
        scratch = lab.LOCAL / 'turbo' / f'ddmin-{os.getpid()}-{time.time_ns()}'
        try:
            probe_result = run_matrix(
                {'domain': 'ddmin', 'clusters': [probe]}, binary=binary, work_dir=scratch,
                include_quarantined=True, isolate=False, keep_work=False,
                timeout=ddmin_timeout or timeout, quiet=True, minimize=False,
                verify_noop=False, write_last=False, root=root)
            return bool(probe_result['failed_clusters'])
        finally:
            shutil.rmtree(scratch, ignore_errors=True)

    if failed and isolate:
        for row in failed:
            cluster = next(c for c in clusters if c['id'] == row['cluster'])
            original = list(cluster['ops'])
            minimized, runs = (minimize_cluster(cluster, ddmin_runner, ddmin_max_runs)
                               if minimize else (original, 0))
            row['original_commands'] = len(_recorded_ops(cluster))
            row['minimized_commands'] = len(_recorded_ops({'ops': minimized}))
            row['ddmin_runs'] = runs
            reduced = dict(cluster)
            reduced['ops'] = minimized
            path = ROOT / 'tools' / f'repro_turbo_{_slug(row["cluster"])}.py'
            write_repro(reduced, None, path)
            row['repro'] = str(path.relative_to(ROOT))
            repros.append(str(path.relative_to(ROOT)))
    result = {
        'schema': 1, 'domain': domain, 'generated': stamp, 'binary': str(binary),
        'wall_seconds': round(elapsed, 2), 'clusters': len(clusters),
        'seconds_per_cluster': round(elapsed / len(clusters), 3),
        'records': report.get('commands', 0),
        'passed': report.get('commands', 0) - len(mismatches),
        'failed_clusters': [row['cluster'] for row in failed],
        'quarantined_skipped': skipped,
        'verify_non_noop': bool(verify_noop),
        'noop_suspects': noop_suspects,
        'results': list(by_cluster.values()),
        'repros': repros,
        'work_dir': str(work),
        'report': str(run_dir / 'report.json'),
    }
    (work / 'turbo-report.json').write_text(json.dumps(result, indent=2) + '\n', encoding='utf-8')
    if write_last:
        LAST_RUN.parent.mkdir(parents=True, exist_ok=True)
        LAST_RUN.write_text(json.dumps(result, indent=2) + '\n', encoding='utf-8')
    if not quiet:
        print(f'mega-harness: {result["passed"]}/{result["records"]} records match; '
              f'{len(failed)}/{len(clusters)} clusters diverge; '
              f'{result["wall_seconds"]}s ({result["seconds_per_cluster"]}s/cluster)', flush=True)
        shown = 0
        for row in failed:
            print(f'  FAIL {row["cluster"]}: {len(row["mismatches"])} record(s) '
                  f'[{row.get("original_commands", "?")} -> {row.get("minimized_commands", "?")} cmds, '
                  f'{row.get("ddmin_runs", 0)} ddmin runs] -> {row.get("repro")}', flush=True)
            for mismatch in row['mismatches']:
                for line in mismatch.get('diff', [])[:20]:
                    print(f'    {row["cluster"]}:{mismatch["label"]} | {line}', flush=True)
                shown += 1
                if shown >= 40:
                    break
        if noop_suspects:
            print(f'  NOOP_SUSPECT {len(noop_suspects)}: ' + ', '.join(noop_suspects), flush=True)
    if not keep_work:
        shutil.rmtree(work / 'run' / 'vanilla', ignore_errors=True)
        shutil.rmtree(work / 'run' / 'rust', ignore_errors=True)
    return result


def load_quarantine_matrix():
    """Union every generated matrix so a quarantine id is found wherever it lives."""
    clusters, seen = [], set()
    for path in sorted((ROOT / 'tools').glob('matrix_*.json')):
        try:
            data = json.loads(path.read_text(encoding='utf-8'))
        except (OSError, ValueError):
            continue
        for cluster in data.get('clusters', ()):
            if cluster['id'] not in seen:
                seen.add(cluster['id'])
                clusters.append(cluster)
    return {'domain': 'quarantine', 'clusters': clusters}


def recheck_quarantine(matrix=None, binary=None, root=None, auto_unquarantine=False,
                       work_dir=None, timeout=3600, quiet=False, **kwargs):
    """Re-run every quarantined case; promote the ones that now match vanilla."""
    entries = quarantine_entries()
    ids = [entry['id'] for entry in entries]
    source = matrix or load_quarantine_matrix()
    by_id = {cluster['id']: cluster for cluster in source['clusters']}
    clusters = [by_id[qid] for qid in ids if qid in by_id]
    missing = [qid for qid in ids if qid not in by_id]
    if not clusters:
        raise SystemExit('mega-harness: no quarantined cluster found in the matrices')
    result = run_matrix({'domain': 'quarantine', 'clusters': clusters}, binary=binary,
                        work_dir=work_dir, include_quarantined=True, isolate=False,
                        keep_work=True, timeout=timeout, quiet=True, minimize=False,
                        verify_noop=True, write_last=False, root=root, **kwargs)
    failed = set(result['failed_clusters'])
    fixed = [qid for qid in ids if qid in by_id and qid not in failed]
    still = [qid for qid in ids if qid in by_id and qid in failed]
    report = {'checked': len(clusters), 'fixed': fixed, 'still_failing': still,
              'missing_from_matrices': missing, 'results': result['results'],
              'work_dir': result['work_dir']}
    RECHECK_REPORT.parent.mkdir(parents=True, exist_ok=True)
    RECHECK_REPORT.write_text(json.dumps(report, indent=2) + '\n', encoding='utf-8')
    if not quiet:
        print(f'quarantine recheck: {len(still)} still fail, {len(fixed)} fixed'
              + (f', {len(missing)} not in a matrix' if missing else ''))
        for qid in fixed:
            print(f'  FIXED / READY TO PROMOTE {qid}')
        for qid in still:
            print(f'  still failing {qid}')
        for qid in missing:
            print(f'  no matrix case {qid}')
    if auto_unquarantine and fixed:
        fixed_ids = set(fixed)
        remaining = [entry for entry in entries if entry['id'] not in fixed_ids]
        QUARANTINE.write_text(json.dumps(remaining, indent=2) + '\n', encoding='utf-8')
        if not quiet:
            print(f'auto-unquarantined {len(fixed)} case(s); {len(remaining)} remain')
    return report


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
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
                        help='flag tick plots whose vanilla output never changes state')
    parser.add_argument('--recheck-quarantine', action='store_true',
                        help='re-run every case in tools/quarantine.json')
    parser.add_argument('--auto-unquarantine', action='store_true',
                        help='remove now-passing cases from tools/quarantine.json')
    args = parser.parse_args(argv)
    if args.recheck_quarantine:
        matrix = None
        if args.inline:
            matrix = json.loads(args.inline)
        elif args.matrix:
            matrix = json.loads(args.matrix.read_text(encoding='utf-8'))
        report = recheck_quarantine(matrix, binary=args.binary, root=args.root,
                                    auto_unquarantine=args.auto_unquarantine,
                                    work_dir=args.work_dir, timeout=args.timeout,
                                    ddmin_timeout=args.ddmin_timeout)
        raise SystemExit(0)
    if args.inline:
        matrix = json.loads(args.inline)
    elif args.matrix:
        matrix = json.loads(args.matrix.read_text(encoding='utf-8'))
    else:
        raise SystemExit('mega-harness: --matrix or --inline is required')
    only = [s for s in (args.only or '').split(',') if s]
    result = run_matrix(matrix, binary=args.binary, work_dir=args.work_dir, only=only,
                        include_quarantined=args.include_quarantined,
                        isolate=not args.no_isolate, keep_work=args.keep_work,
                        timeout=args.timeout, minimize=not args.no_ddmin,
                        ddmin_max_runs=args.ddmin_max_runs, ddmin_timeout=args.ddmin_timeout,
                        verify_noop=args.verify_non_noop, root=args.root)
    raise SystemExit(1 if result['failed_clusters'] else 0)


if __name__ == '__main__':
    main()
