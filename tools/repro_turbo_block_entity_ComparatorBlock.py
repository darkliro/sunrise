#!/usr/bin/env python3
"""#7955 block_entity:ComparatorBlock - OutputSignal 7 becomes 0 after one tick."""
import json, sys
from pathlib import Path
ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import mega_harness_driver as m


def cmd(text, label, expect=None):
    op = {'op': 'cmd', 'cmd': text, 'label': label}
    if expect is not None:
        op['expect_result'] = expect
    return op


def setup(text, label):
    op = cmd(text, label)
    op['record'] = False
    return op


def cluster(cid, label, ops):
    return {'id': cid, 'label': label, 'kind': 'repro', 'plot': 0, 'origin': [0, 200, 0], 'ops': ops}


SYNC = {'op': 'sync_randoms', 'uniquifier': 79530, 'entity_id': 7_953_000, 'level_seed': 7953}
OPS = [
    SYNC,
    setup('/setblock 7 200 7 minecraft:comparator', 'place'),
    cmd('/execute if block 7 200 7 minecraft:comparator', 'identity-block', 1),
    setup('/data merge block 7 200 7 {OutputSignal:7}', 'merge'),
    cmd('/execute if data block 7 200 7 {OutputSignal:7}', 'witness-before-tick', 1),
    {'op': 'tick', 'n': 1, 'record': True},
    cmd('/execute if data block 7 200 7 {OutputSignal:7}', 'witness-after-tick'),
    cmd('/data get block 7 200 7 OutputSignal', 'after-OutputSignal'),
]
CLUSTER = cluster('block_entity:ComparatorBlock', 'comparator OutputSignal overwritten on tick', OPS)


if __name__ == '__main__':
    m.main(['--inline', json.dumps({'domain': 'repro', 'clusters': [CLUSTER]}), '--include-quarantined',
            '--root', str(ROOT), *sys.argv[1:]])
