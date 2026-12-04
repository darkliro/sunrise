"""Minimal repro: vanilla 26.3 `/summon` drops an armor stand's HandItems, while Sunrise keeps the typed item."""

import argparse
import json
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import anvil_roundtrip_mega as mega, lab  # noqa: E402
from tools.snbt import SnbtError, parse_snbt  # noqa: E402

CASES = [['armor_stand_handitems', [
    {'op': 'cmd', 'cmd': '/gamerule spawn_mobs false', 'record': False},
    {'op': 'cmd', 'cmd': '/gamerule advance_time false', 'record': False},
    {'op': 'cmd', 'cmd': '/forceload add 8 -8 24 8', 'record': False},
    {'op': 'cmd', 'cmd': '/tick freeze', 'record': False},
    {'op': 'cmd', 'cmd': (
        'summon minecraft:armor_stand 12.5 200 0.5 {Tags:["w2hand"],NoGravity:1b,'
        'HandItems:[{id:"minecraft:diamond_sword",count:1},{}]}'), 'record': False},
    {'op': 'cmd', 'cmd': 'data get entity @e[tag=w2hand,limit=1] HandItems[0].id', 'record': True},
    {'op': 'cmd', 'cmd': 'data get entity @e[tag=w2hand,limit=1] HandItems', 'record': True},
]]]
REFUSAL = 'Found no elements matching HandItems'
DATA = re.compile(r' has the following .*? data: (.*)$')


def message_text(row):
    return '\n'.join(''.join(span[0] for span in line) for line in row.get('messages') or [])


def payload(row):
    match = DATA.search(message_text(row))
    return parse_snbt(match.group(1)) if match else None


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, help='a built sunrise-client (default: cargo build --profile fast)')
    parser.add_argument('--keep', action='store_true', help='keep the run directory')
    args = parser.parse_args(argv)
    keep = args.keep
    mega.verify_artifacts()
    binary = mega.resolve_binary(args.binary)
    (lab.LOCAL / 'wave2').mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix='anvil-handitems-', dir=str(lab.LOCAL / 'wave2')))

    def fail(code, message):
        nonlocal keep
        keep = True
        print(message, file=sys.stderr)
        print(f'report kept at {work}', file=sys.stderr)
        return code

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
            return fail(result.returncode, 'the command-exec harness failed')
        vanilla = [json.loads(line) for line in (work / 'run' / 'vanilla.jsonl').read_text().splitlines()]
        rust = [json.loads(line) for line in (work / 'run' / 'rust.jsonl').read_text().splitlines()]
        recorded = [op['cmd'] for op in CASES[0][1] if op['op'] == 'cmd' and op.get('record', True)]
        mismatches = [json.loads(line) for line in (work / 'run' / 'mismatches.jsonl').read_text().splitlines()]
        unrelated = [row for row in mismatches if row['cmd'] not in recorded]
        for row in unrelated:
            print('UNRELATED', row['cmd'])
        if unrelated:
            return fail(1, 'unrelated mismatches appeared')
        vanilla_rows = {row['cmd']: row for row in vanilla if row.get('cmd') in recorded}
        rust_rows = {row['cmd']: row for row in rust if row.get('cmd') in recorded}
        if set(vanilla_rows) != set(recorded) or set(rust_rows) != set(recorded):
            return fail(2, 'a recorded command has no oracle row')
        for command in recorded:
            if message_text(vanilla_rows[command]).strip() != REFUSAL:
                return fail(1, f'vanilla did not refuse {command}: {vanilla_rows[command]!r}')
        try:
            item_id = payload(rust_rows[recorded[0]])
            hand_items = payload(rust_rows[recorded[1]])
        except SnbtError as error:
            return fail(1, f'sunrise payload is not SNBT: {error}')
        if item_id != ('str', 'minecraft:diamond_sword') or not isinstance(hand_items, list):
            return fail(1, f'sunrise payload differs: {item_id!r} {hand_items!r}')
        first = hand_items[0] if hand_items else None
        if not isinstance(first, dict) or first.get('id') != ('str', 'minecraft:diamond_sword'):
            return fail(1, f'sunrise HandItems[0] differs: {first!r}')
        print('typed signature reproduced:', item_id, 'HandItems[0].id =', first['id'])
        return 0
    finally:
        if not keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == '__main__':
    sys.exit(main())
