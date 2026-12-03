#!/usr/bin/env python3
"""#7954 ai_tick_ground:Pig - grounded variant of the Pig summon/NBT drift."""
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
    setup('/summon minecraft:pig 7.5 201 7.5 {Tags:["turbo_ground"],NoAI:0b,Saddle:1b}', 'summon'),
    cmd('/execute if entity @e[type=minecraft:pig,x=1,y=199,z=1,dx=13,dy=8,dz=13,limit=1]', 'identity-summon', 1),
    cmd('/data get entity @e[type=minecraft:pig,x=1,y=199,z=1,dx=13,dy=8,dz=13,limit=1] Saddle', 'witness-Saddle'),
    {'op': 'tick', 'n': 20, 'record': True},
    cmd('/data get entity @e[type=minecraft:pig,x=1,y=199,z=1,dx=13,dy=8,dz=13,limit=1] Saddle', 'after-Saddle'),
]
CLUSTER = cluster('ai_tick_ground:Pig', 'grounded Pig summon/NBT drift', OPS)


if __name__ == '__main__':
    m.main(['--inline', json.dumps({'domain': 'repro', 'clusters': [CLUSTER]}), '--include-quarantined',
            '--root', str(ROOT), *sys.argv[1:]])
