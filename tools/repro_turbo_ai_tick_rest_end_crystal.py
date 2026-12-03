#!/usr/bin/env python3
"""#538 ai_tick_rest:end_crystal - the summon Motion (0.25) must be applied."""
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
    setup('/summon minecraft:end_crystal 7.5 201 7.5 {Tags:["repro"],NoGravity:1b,Motion:[0.25,0.0,0.0]}', 'summon'),
    cmd('/execute if entity @e[type=minecraft:end_crystal,x=1,y=199,z=1,dx=13,dy=8,dz=13,limit=1]', 'identity-summon', 1),
    cmd('/data get entity @e[type=minecraft:end_crystal,x=1,y=199,z=1,dx=13,dy=8,dz=13,limit=1] Motion[0]', 'witness-motion-x'),
    {'op': 'tick', 'n': 1, 'record': True},
    cmd('/data get entity @e[type=minecraft:end_crystal,x=1,y=199,z=1,dx=13,dy=8,dz=13,limit=1] Motion[0]', 'after-motion-x'),
]
CLUSTER = cluster('ai_tick_rest:end_crystal', 'end crystal summon Motion drop', OPS)


if __name__ == '__main__':
    m.main(['--inline', json.dumps({'domain': 'repro', 'clusters': [CLUSTER]}), '--include-quarantined',
            '--root', str(ROOT), *sys.argv[1:]])
