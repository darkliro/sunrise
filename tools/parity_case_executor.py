#!/usr/bin/env python3
"""Run one data-backed parity case document through the strict command runner: the case, groups, args and provenance are data, and the binary comes from the checkout, TURBO_BINARY or --binary."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))
from tools import parity_paths  # noqa: E402

SCHEMA = 1


def _validate_groups(groups, path):
    if not isinstance(groups, list) or not groups:
        raise SystemExit(f'parity-case: {path}: groups must be a non-empty list')
    for item in groups:
        if (not isinstance(item, list) or len(item) != 2 or not isinstance(item[0], str)
                or not isinstance(item[1], list)):
            raise SystemExit(f'parity-case: {path}: every group is [name, ops]')
        for op in item[1]:
            if not isinstance(op, dict) or not isinstance(op.get('op'), str):
                raise SystemExit(f'parity-case: {path}: every op is an object with an op name')


def load(path):
    """Load one case document and reject anything the runner cannot execute as data."""
    path = Path(path)
    try:
        data = json.loads(path.read_text(encoding='utf-8'))
    except (OSError, ValueError) as error:
        raise SystemExit(f'parity-case: cannot read {path}: {error}')
    if not isinstance(data, dict) or data.get('schema') != SCHEMA:
        raise SystemExit(f'parity-case: {path}: unsupported schema')
    _validate_groups(data.get('groups'), path)
    args = data.get('args')
    if args is None:
        data['args'] = {}
    elif not isinstance(args, dict):
        raise SystemExit(f'parity-case: {path}: args must be an object')
    return data


def _binary(explicit):
    if explicit:
        return Path(explicit).expanduser().resolve()
    return parity_paths.binary(parity_paths.resolve_root())


def execute(data, run_dir, binary=None):
    """Write the group file and run the command runner once; return its exit code."""
    build = Path(run_dir).expanduser().resolve()
    build.mkdir(parents=True, exist_ok=True)
    groups_path = build / 'groups.json'
    groups_path.write_text(json.dumps(data['groups'], ensure_ascii=False), encoding='utf-8')
    chosen = _binary(binary)
    if not chosen.is_file():
        raise SystemExit(f'parity-case: Sunrise binary not found: {chosen} '
                         '(pass --binary or set TURBO_BINARY)')
    args = data.get('args') or {}
    command = [sys.executable, str(ROOT / 'tools' / 'test_command_exec_parity.py'),
               '--groups-file', str(groups_path), '--binary', str(chosen),
               '--work-dir', str(build), '--limit', str(args.get('limit', 500))]
    env = dict(os.environ)
    env['CARGO_TARGET_DIR'] = str(parity_paths.cargo_target())
    proc = subprocess.run(command, cwd=str(ROOT), env=env, capture_output=True, text=True)
    log = proc.stdout + '\n---stderr---\n' + proc.stderr
    (build / 'executor.log').write_text(log, encoding='utf-8')
    (build / 'execution.json').write_text(json.dumps({
        'schema': SCHEMA, 'case': data.get('case'), 'args': args,
        'provenance': data.get('provenance'), 'returncode': proc.returncode,
        'binary': str(chosen),
    }, indent=2) + '\n', encoding='utf-8')
    sys.stdout.write(log)
    return proc.returncode


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('case', type=Path,
                        help='data-backed case document (case + groups + args + provenance)')
    parser.add_argument('--binary', type=Path,
                        help='Sunrise binary (default: TURBO_BINARY or the checkout target)')
    parser.add_argument('--work-dir', type=Path,
                        help='fresh scratch directory for the runner output')
    args = parser.parse_args(argv)
    data = load(args.case)
    run_dir = args.work_dir or args.case.with_name(args.case.name + '.run')
    return execute(data, run_dir, args.binary)


if __name__ == '__main__':
    raise SystemExit(main())
