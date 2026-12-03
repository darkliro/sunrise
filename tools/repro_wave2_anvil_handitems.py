#!/usr/bin/env python3
"""Minimal repro: vanilla 26.3 `/summon` drops an armor stand's HandItems.

Wave 2 Anvil finding. Both engines receive the same summon and are asked for
`HandItems[0].id`; vanilla answers "Found no elements matching HandItems" (the
command NBT went through its datafixer and the equipment is not in the live
tag), Sunrise answers `"minecraft:diamond_sword"`.

Exit status: 0 = the exact vanilla-refusal/Sunrise-sword signature is
reproduced, 1 = it is not or an unrelated mismatch appeared, otherwise the
child harness's exit code.

Run: python3 tools/repro_wave2_anvil_handitems.py [--binary PATH] [--keep]
"""
import argparse
import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import lab  # noqa: E402
from tools import anvil_roundtrip_mega as mega  # noqa: E402

CASES = [['armor_stand_handitems', [
    {'op': 'cmd', 'cmd': '/gamerule spawn_mobs false', 'record': False},
    {'op': 'cmd', 'cmd': '/gamerule advance_time false', 'record': False},
    {'op': 'cmd', 'cmd': '/forceload add 8 -8 24 8', 'record': False},
    {'op': 'cmd', 'cmd': '/tick freeze', 'record': False},
    {'op': 'cmd', 'cmd': (
        'summon minecraft:armor_stand 12.5 200 0.5 {Tags:["w2hand"],NoGravity:1b,'
        'HandItems:[{id:"minecraft:diamond_sword",count:1},{}]}'), 'record': False},
    {'op': 'cmd', 'cmd': '/data get entity @e[tag=w2hand,limit=1] HandItems[0].id', 'record': True},
    {'op': 'cmd', 'cmd': '/data get entity @e[tag=w2hand,limit=1] HandItems', 'record': True},
]]]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, help='a built sunrise-client (default: cargo build --profile fast)')
    parser.add_argument('--keep', action='store_true', help='keep the run directory')
    args = parser.parse_args(argv)
    binary = mega.resolve_binary(args.binary)
    (lab.LOCAL / 'wave2').mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix='anvil-handitems-', dir=str(lab.LOCAL / 'wave2')))
    try:
        groups = work / 'groups.json'
        groups.write_text(json.dumps(CASES), encoding='utf-8')
        result = subprocess.run(
            [sys.executable, str(ROOT / 'tools' / 'test_command_exec_parity.py'),
             '--groups-file', str(groups), '--binary', str(binary),
             '--work-dir', str(work / 'run'), '--allow-gaps', '--limit', '20'],
            cwd=str(ROOT), capture_output=True, text=True)
        print(result.stdout[-3000:])
        if result.returncode:
            print(result.stderr[-1000:], file=sys.stderr)
            return result.returncode
        vanilla = [json.loads(line) for line in (work / 'run' / 'vanilla.jsonl').read_text().splitlines()]
        rust = [json.loads(line) for line in (work / 'run' / 'rust.jsonl').read_text().splitlines()]
        if len(vanilla) < 2 or len(rust) < 2:
            print('run failed: no oracle records', file=sys.stderr)
            return 2
        recorded = [op['cmd'] for op in CASES[0][1] if op['op'] == 'cmd' and op.get('record', True)]
        mismatches = [json.loads(line) for line in (work / 'run' / 'mismatches.jsonl').read_text().splitlines()]
        unrelated = [row for row in mismatches if row['cmd'] not in recorded]
        for row in unrelated:
            print('UNRELATED', row['cmd'])
        if unrelated:
            return 1
        print('java   :', vanilla[-2])
        print('sunrise:', rust[-2])
        for reference, actual in zip(vanilla[-2:], rust[-2:]):
            if 'Found no elements matching HandItems' not in json.dumps(reference):
                print('vanilla did not refuse HandItems', file=sys.stderr)
                return 1
            if 'minecraft:diamond_sword' not in json.dumps(actual):
                print('sunrise did not keep the sword', file=sys.stderr)
                return 1
        return 0
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == '__main__':
    sys.exit(main())
