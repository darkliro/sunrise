#!/usr/bin/env python3
"""#7956 ai_tick_rest:dragon_fireball - the impact must leave an area_effect_cloud."""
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
    setup('/setblock 11 200 7 minecraft:stone', 'wall'),
    setup('/setblock 11 201 7 minecraft:stone', 'wall-top'),
    setup('/setblock 4 200 7 minecraft:stone', 'floor'),
    setup('/summon minecraft:dragon_fireball 4.5 201 7.5 {Tags:["repro"],Motion:[1.0,0.0,0.0]}', 'summon'),
    cmd('/execute if entity @e[type=minecraft:dragon_fireball,x=1,y=199,z=1,dx=13,dy=8,dz=13,limit=1]', 'identity-summon', 1),
    {'op': 'tick', 'n': 30, 'record': True},
    cmd('/execute unless entity @e[type=minecraft:dragon_fireball,x=1,y=199,z=1,dx=13,dy=8,dz=13,limit=1]', 'projectile-consumed', 1),
    cmd('/execute if entity @e[type=minecraft:area_effect_cloud,x=1,y=199,z=1,dx=13,dy=8,dz=13,limit=1]', 'witness-area-effect-cloud'),
]
CLUSTER = cluster('ai_tick_rest:dragon_fireball', 'dragon fireball impact side effect', OPS)


if __name__ == '__main__':
    m.main(['--inline', json.dumps({'domain': 'repro', 'clusters': [CLUSTER]}), '--include-quarantined',
            '--root', str(ROOT), *sys.argv[1:]])
