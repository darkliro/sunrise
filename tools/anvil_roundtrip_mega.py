#!/usr/bin/env python3
"""Anvil save/reload restart smoke harness for block entities and entities.

Each case is placed in a flat, force-loaded plot, asserted with typed probes,
saved with `save-all flush`, snapshotted while the server still runs, and the
snapshot is reopened and asserted again. It runs on vanilla 26.3 and on
Sunrise; the pilot set runs by default, the generated block-entity/entity
surface with `--scale`.

This is same-engine restart coverage: an engine reopens the world it wrote.
It is not an Anvil compatibility proof; `tools/test_save_roundtrip_parity.py`
stays authoritative for vanilla -> Sunrise -> vanilla region-file comparison.
The cross-engine comparison here checks that both engines answer the same
typed console probes before and after their own restart, and that generated
cases persist the expected entity/block-entity id in the region files.

Usage: python3 tools/anvil_roundtrip_mega.py [--scale] [--only id,id]
       [--neutrality] [--sample N] [--binary PATH] [--work-dir DIR] [--keep]
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import anvil_dump, entity_save_reload as esr, lab  # noqa: E402

SERVER = lab.GAME / 'jars' / 'server.jar'
RUN = lab.LOCAL / 'wave2' / 'anvil'
PLOT_Y = 200
FLOOR_Y = 199
PLOT_Z = 0
PLOTS_PER_STRIP = 50
MAX_FORCELOAD_CHUNKS = 256
MAX_FILL_BLOCKS = 32768

REFUSED = re.compile(
    r'No entity was found|The target block is not a block entity|Found no elements|Unknown|Expected|'
    r'Incorrect|Invalid|Could not|Unable|Failed|error', re.I)
ABSENT = re.compile(r'No entity was found|The target block is not a block entity|Found no elements')
DATA = re.compile(r' has the following .*? data: (.*)$')


def plot(index: int):
    """The block position of case `index`: one 16-block plot, all at z=0."""
    return 100 + index * 16, PLOT_Y, PLOT_Z


# (id, setup, checks). A check prefixed with `!` expects absence.
CASES = [
    ('stairs', ['setblock 100 200 0 minecraft:oak_stairs[facing=east,half=top,shape=straight,waterlogged=true]'],
     ['execute if block 100 200 0 minecraft:oak_stairs[facing=east,half=top,shape=straight,waterlogged=true] run say A']),
    ('slab', ['setblock 116 200 0 minecraft:stone_brick_slab[type=double,waterlogged=false]'],
     ['execute if block 116 200 0 minecraft:stone_brick_slab[type=double] run say A']),
    ('wall', ['setblock 132 200 0 minecraft:mud_brick_wall[east=tall,north=low,up=true,waterlogged=true]'],
     ['execute if block 132 200 0 minecraft:mud_brick_wall[east=tall,north=low,up=true] run say A']),
    ('door', ['setblock 148 200 0 minecraft:jungle_door[facing=south,half=upper,hinge=right,open=true,powered=true]'],
     ['execute if block 148 200 0 minecraft:jungle_door[facing=south,half=upper,hinge=right,open=true,powered=true] run say A']),
    ('trapdoor', ['setblock 164 200 0 minecraft:iron_trapdoor[facing=west,half=top,open=true,powered=true,waterlogged=true]'],
     ['execute if block 164 200 0 minecraft:iron_trapdoor[facing=west,half=top,open=true,powered=true] run say A']),
    ('repeater', ['setblock 180 200 0 minecraft:repeater[delay=4,facing=north,locked=true,powered=true]'],
     ['execute if block 180 200 0 minecraft:repeater[delay=4,facing=north,locked=true,powered=true] run say A']),
    ('comparator', ['setblock 196 200 0 minecraft:comparator[facing=east,mode=subtract,powered=true]'],
     ['execute if block 196 200 0 minecraft:comparator[facing=east,mode=subtract,powered=true] run say A']),
    ('piston', ['setblock 212 200 0 minecraft:sticky_piston[extended=true,facing=down]'],
     ['execute if block 212 200 0 minecraft:sticky_piston[extended=true,facing=down] run say A']),
    ('observer', ['setblock 228 200 0 minecraft:observer[facing=up]'],
     ['execute if block 228 200 0 minecraft:observer[facing=up] run say A']),
    ('note_block', ['setblock 244 200 0 minecraft:note_block[instrument=bit,note=17,powered=true]'],
     ['execute if block 244 200 0 minecraft:note_block[instrument=bit,note=17,powered=true] run say A']),
    ('banner', ['setblock 260 200 0 minecraft:red_banner[rotation=7]'],
     ['execute if block 260 200 0 minecraft:red_banner[rotation=7] run say A']),
    ('bed', ['setblock 276 200 0 minecraft:red_bed[facing=west,occupied=true,part=head]'],
     ['execute if block 276 200 0 minecraft:red_bed[facing=west,occupied=true,part=head] run say A']),
    ('candle', ['setblock 292 200 0 minecraft:purple_candle[candles=3,lit=true,waterlogged=true]'],
     ['execute if block 292 200 0 minecraft:purple_candle[candles=3,lit=true,waterlogged=true] run say A']),
    ('chest', ['setblock 308 200 0 minecraft:chest[facing=east,type=right,waterlogged=false]{CustomName:\'{"text":"W2 chest"}\',Items:[{Slot:0b,id:"minecraft:diamond",count:5},{Slot:26b,id:"minecraft:oak_log",count:64}]}'],
     ['data get block 308 200 0 Items', 'data get block 308 200 0 CustomName',
      'execute if block 308 200 0 minecraft:chest[facing=east,type=right] run say A']),
    ('barrel', ['setblock 324 200 0 minecraft:barrel[facing=down,open=true]{Items:[{Slot:3b,id:"minecraft:golden_apple",count:2}]}'],
     ['data get block 324 200 0 Items']),
    ('furnace', ['setblock 340 200 0 minecraft:blast_furnace[facing=north]{cooking_time_spent:120s,cooking_total_time:200s,lit_time_remaining:0s,lit_total_time:0s,Items:[{Slot:0b,id:"minecraft:raw_iron",count:8},{Slot:1b,id:"minecraft:coal",count:9},{Slot:2b,id:"minecraft:iron_ingot",count:3}]}'],
     ['data get block 340 200 0 cooking_time_spent', 'data get block 340 200 0 cooking_total_time', 'data get block 340 200 0 Items']),
    ('hopper', ['setblock 356 200 0 minecraft:hopper[enabled=false,facing=west]{Items:[{Slot:0b,id:"minecraft:redstone",count:12}]}'],
     ['data get block 356 200 0 TransferCooldown', 'data get block 356 200 0 Items']),
    ('dispenser', ['setblock 372 200 0 minecraft:dispenser[facing=south,triggered=true]{Items:[{Slot:4b,id:"minecraft:arrow",count:32}]}'],
     ['data get block 372 200 0 Items', 'execute if block 372 200 0 minecraft:dispenser[triggered=true] run say A']),
    ('shulker', ['setblock 388 200 0 minecraft:light_blue_shulker_box[facing=up]{Items:[{Slot:0b,id:"minecraft:emerald",count:64}]}'],
     ['data get block 388 200 0 Items']),
    ('sign', ['setblock 404 200 0 minecraft:oak_sign[rotation=3,waterlogged=true]{is_waxed:1b,front_text:{color:"lime",has_glowing_text:1b,messages:[\'{"text":"wave2"}\',\'{"text":"line two"}\',\'{"text":""}\',\'{"text":""}\']}}'],
     ['data get block 404 200 0 front_text', 'data get block 404 200 0 is_waxed']),
    ('lectern', ['setblock 420 200 0 minecraft:lectern[facing=east,has_book=true,powered=true]{Book:{id:"minecraft:written_book",count:1,components:{"minecraft:written_book_content":{title:{raw:"W2"},author:"dark",pages:["page one","page two"]}}},Page:1}'],
     ['data get block 420 200 0 Page', 'data get block 420 200 0 Book.id']),
    ('beehive', ['setblock 436 200 0 minecraft:beehive[facing=north,honey_level=4]'],
     ['execute if block 436 200 0 minecraft:beehive[honey_level=4] run say A']),
    ('cauldron', ['setblock 452 200 0 minecraft:water_cauldron[level=3]'],
     ['execute if block 452 200 0 minecraft:water_cauldron[level=3] run say A']),
    ('composter', ['setblock 468 200 0 minecraft:composter[level=7]'],
     ['execute if block 468 200 0 minecraft:composter[level=7] run say A']),
    ('bell', ['setblock 484 200 0 minecraft:bell[attachment=double_wall,facing=south,powered=true]'],
     ['execute if block 484 200 0 minecraft:bell[attachment=double_wall,facing=south,powered=true] run say A']),
    ('jukebox', ['setblock 500 200 0 minecraft:jukebox[has_record=true]{RecordItem:{id:"minecraft:music_disc_cat",count:1}}'],
     ['data get block 500 200 0 RecordItem.id']),
    ('campfire', ['setblock 516 200 0 minecraft:campfire[facing=east,lit=false,signal_fire=true,waterlogged=true]{Items:[{Slot:0b,id:"minecraft:porkchop",count:1},{Slot:2b,id:"minecraft:potato",count:3}],CookingTimes:[I;0,0,0,0],CookingTotalTimes:[I;0,600,0,0]}'],
     ['data get block 516 200 0 Items', 'data get block 516 200 0 CookingTimes']),
    ('brewing', ['setblock 532 200 0 minecraft:brewing_stand{Items:[{Slot:0b,id:"minecraft:nether_wart",count:4},{Slot:1b,id:"minecraft:potion",count:1,components:{"minecraft:potion_contents":{potion:"minecraft:swiftness"}}},{Slot:3b,id:"minecraft:blaze_powder",count:2}],BrewTime:0s,Fuel:12b}'],
     ['data get block 532 200 0 BrewTime', 'data get block 532 200 0 Items']),
    ('bee_nest', ['setblock 548 200 0 minecraft:bee_nest[facing=west,honey_level=2]{bees:[{entity_data:{id:"minecraft:bee",CustomName:\'{"text":"w2bee"}\'},ticks_in_hive:40,min_ticks_in_hive:600}]}'],
     ['data get block 548 200 0 bees[0].entity_data.CustomName']),
    ('decorated_pot', ['setblock 564 200 0 minecraft:decorated_pot{item:{id:"minecraft:heart_pottery_sherd",count:1}}'],
     ['data get block 564 200 0 item.id']),
    ('armor_stand', ['summon minecraft:armor_stand 580.5 200 0.5 {Tags:["w2armor"],CustomName:\'{"text":"W2 stand"}\',Invisible:1b,NoGravity:1b,Pose:{Head:[10f,20f,30f],LeftArm:[-45f,0f,0f]},HandItems:[{id:"minecraft:diamond_sword",count:1},{}],ArmorItems:[{},{},{id:"minecraft:golden_helmet",count:1},{}]}'],
     ['execute if entity @e[type=minecraft:armor_stand,tag=w2armor,limit=1] run say A',
      'data get entity @e[type=minecraft:armor_stand,tag=w2armor,limit=1] CustomName',
      'data get entity @e[type=minecraft:armor_stand,tag=w2armor,limit=1] Pose.Head',
      'data get entity @e[type=minecraft:armor_stand,tag=w2armor,limit=1] HandItems[0].id']),
    ('item_display', ['summon minecraft:item_display 596.5 201 0.5 {Tags:["w2display"],Item:{id:"minecraft:diamond",count:1},Transformation:{translation:[1f,2f,3f],scale:[0.5f,0.5f,0.5f],left_rotation:[0f,0f,0f,1f],right_rotation:[0f,0f,0f,1f]},brightness:{sky:12,block:7},view_range:2f}'],
     ['execute if entity @e[type=minecraft:item_display,tag=w2display,limit=1] run say A',
      'data get entity @e[type=minecraft:item_display,tag=w2display,limit=1] Item.id',
      'data get entity @e[type=minecraft:item_display,tag=w2display,limit=1] view_range']),
    ('chest_minecart', ['summon minecraft:chest_minecart 612.5 200 0.5 {Tags:["w2cart"],Items:[{Slot:0b,id:"minecraft:rail",count:16}]}'],
     ['execute if entity @e[type=minecraft:chest_minecart,tag=w2cart,limit=1] run say A',
      'data get entity @e[type=minecraft:chest_minecart,tag=w2cart,limit=1] Items[0].id']),
    ('boat_passenger', ['summon minecraft:oak_boat 628.5 200 0.5 {Tags:["w2boat"]}',
                         'summon minecraft:pig 628.5 200 0.5 {Tags:["w2pig"],NoAI:1b,Silent:1b,CustomName:\'{"text":"w2pig"}\'}',
                         'ride @e[type=minecraft:pig,tag=w2pig,limit=1] mount @e[type=minecraft:oak_boat,tag=w2boat,limit=1]'],
     ['data get entity @e[type=minecraft:oak_boat,tag=w2boat,limit=1] Passengers[0].id',
      'data get entity @e[type=minecraft:pig,tag=w2pig,limit=1] CustomName']),
    ('tnt', ['summon minecraft:tnt 644.5 200 0.5 {Tags:["w2tnt"],fuse:200s}'],
     ['data get entity @e[type=minecraft:tnt,tag=w2tnt,limit=1] fuse']),
    ('zombie', ['summon minecraft:zombie 660.5 200 0.5 {Tags:["w2zombie"],CustomName:\'{"text":"W2 zombie"}\',Health:7.5f,CanPickUpLoot:1b,NoAI:1b,NoGravity:1b,Invulnerable:1b,PersistenceRequired:1b,ArmorItems:[{},{},{id:"minecraft:iron_helmet",count:1},{}]}'],
     ['data get entity @e[type=minecraft:zombie,tag=w2zombie,limit=1] Health',
      'data get entity @e[type=minecraft:zombie,tag=w2zombie,limit=1] CustomName']),
    ('villager', ['summon minecraft:villager 676.5 200 0.5 {Tags:["w2villager"],NoAI:1b,NoGravity:1b,Invulnerable:1b,PersistenceRequired:1b,VillagerData:{type:"minecraft:plains",profession:"minecraft:librarian",level:3},Offers:{Recipes:[{buy:{id:"minecraft:emerald",count:1},sell:{id:"minecraft:bookshelf",count:1},maxUses:12,uses:4}]}}'],
     ['data get entity @e[type=minecraft:villager,tag=w2villager,limit=1] VillagerData.level',
      'data get entity @e[type=minecraft:villager,tag=w2villager,limit=1] Offers.Recipes[0].uses']),
]
PILOT_CASES = list(CASES)

# ---- generated full-coverage cases: one block per BE type, one summon per entity type
BE_BLOCK = {
    'minecraft:banner': 'minecraft:white_banner',
    'minecraft:barrel': 'minecraft:barrel',
    'minecraft:beacon': 'minecraft:beacon',
    'minecraft:beehive': 'minecraft:beehive',
    'minecraft:bell': 'minecraft:bell',
    'minecraft:blast_furnace': 'minecraft:blast_furnace',
    'minecraft:brewing_stand': 'minecraft:brewing_stand',
    'minecraft:brushable_block': 'minecraft:suspicious_sand',
    'minecraft:calibrated_sculk_sensor': 'minecraft:calibrated_sculk_sensor',
    'minecraft:campfire': 'minecraft:campfire',
    'minecraft:chest': 'minecraft:chest',
    'minecraft:chiseled_bookshelf': 'minecraft:chiseled_bookshelf',
    'minecraft:command_block': 'minecraft:command_block',
    'minecraft:comparator': 'minecraft:comparator',
    'minecraft:conduit': 'minecraft:conduit',
    'minecraft:copper_golem_statue': 'minecraft:copper_golem_statue',
    'minecraft:crafter': 'minecraft:crafter',
    'minecraft:creaking_heart': 'minecraft:creaking_heart',
    'minecraft:daylight_detector': 'minecraft:daylight_detector',
    'minecraft:decorated_pot': 'minecraft:decorated_pot',
    'minecraft:dispenser': 'minecraft:dispenser',
    'minecraft:dropper': 'minecraft:dropper',
    'minecraft:enchanting_table': 'minecraft:enchanting_table',
    'minecraft:end_gateway': 'minecraft:end_gateway',
    'minecraft:ender_chest': 'minecraft:ender_chest',
    'minecraft:furnace': 'minecraft:furnace',
    'minecraft:hanging_sign': 'minecraft:oak_hanging_sign',
    'minecraft:hopper': 'minecraft:hopper',
    'minecraft:jigsaw': 'minecraft:jigsaw',
    'minecraft:jukebox': 'minecraft:jukebox',
    'minecraft:lectern': 'minecraft:lectern',
    'minecraft:mob_spawner': 'minecraft:spawner',
    'minecraft:potent_sulfur': 'minecraft:potent_sulfur',
    'minecraft:sculk_catalyst': 'minecraft:sculk_catalyst',
    'minecraft:sculk_sensor': 'minecraft:sculk_sensor',
    'minecraft:sculk_shrieker': 'minecraft:sculk_shrieker',
    'minecraft:shelf': 'minecraft:oak_shelf',
    'minecraft:shulker_box': 'minecraft:shulker_box',
    'minecraft:sign': 'minecraft:oak_sign',
    'minecraft:skull': 'minecraft:skeleton_skull',
    'minecraft:smoker': 'minecraft:smoker',
    'minecraft:structure_block': 'minecraft:structure_block',
    'minecraft:test_block': 'minecraft:test_block',
    'minecraft:test_instance_block': 'minecraft:test_instance_block',
    'minecraft:trapped_chest': 'minecraft:trapped_chest',
    'minecraft:trial_spawner': 'minecraft:trial_spawner',
    'minecraft:vault': 'minecraft:vault',
}
BE_QUARANTINE = {
    'minecraft:end_portal': 'no placeable single block: /setblock refuses a portal block with saved NBT',
    'minecraft:piston': 'BlockEntityTypes.PISTON only attaches to MOVING_PISTON, and /setblock creates '
                        'moving_piston without a block entity (checked on vanilla 26.3); the pilot piston block '
                        'state covers the placement surface',
}
ENTITY_QUARANTINE = {
    'minecraft:armor_stand': 'Wave-2 F1: /summon keeps HandItems that 26.3 drops (#7977)',
    'minecraft:item_display': 'Wave-2 F2: /summon keeps Item that 26.3 drops (#7977)',
    'minecraft:tnt': 'kept in the pilot set: the generated duplicate would not add a distinct field',
}
ENTITY_NEEDS_ARGS = {
    'minecraft:player': '/summon refuses a player entity',
    'minecraft:fishing_bobber': '/summon without an owner/rod creates an invalid bobber',
    'minecraft:leash_knot': '/summon without a leashed entity creates an invalid knot',
    'minecraft:painting': '/summon without a variant/attachment is refused by the placement check',
    'minecraft:cushion': 'block-attached entity: /summon without a valid attachment is refused',
    'minecraft:item_frame': 'block-attached entity: /summon without a valid attachment is refused',
    'minecraft:glow_item_frame': 'block-attached entity: /summon without a valid attachment is refused',
}
# Entities `Entity.saveWithoutId` never writes: observed before the save, absent after the reload.
NO_SAVE = {'ent:lightning_bolt'}
# Known, filed divergences, scoped to the exact stage and field (a new field still fails).
KNOWN = {
    'armor_stand': {'engine.before': {'HandItems[0].id': 7977}, 'engine.after': {'HandItems[0].id': 7977}},
    'item_display': {'engine.before': {'Item.id': 7977}, 'engine.after': {'Item.id': 7977}},
    'be:brewing_stand': {'engine.before': {'total_brew_time': 7973, 'total_fuel': 7973},
                         'engine.after': {'total_brew_time': 7973, 'total_fuel': 7973}},
    'be:structure_block': {'engine.before': {'mode': 7974}, 'engine.after': {'mode': 7974}},
}


def registry_entries(registry: str):
    data = json.loads((lab.RESOURCES / 'registries.json').read_text(encoding='utf-8'))
    return list(data[registry]['entries'])


def generated_cases():
    cases = []
    index = len(CASES)
    for be in registry_entries('minecraft:block_entity_type'):
        if be in BE_QUARANTINE:
            continue
        block = BE_BLOCK[be]
        x, y, z = plot(index)
        index += 1
        cases.append((f'be:{be.removeprefix("minecraft:")}',
                      [f'setblock {x} {y} {z} {block}'],
                      [f'execute if block {x} {y} {z} {block} run say A',
                       f'data get block {x} {y} {z}']))
    for entity in registry_entries('minecraft:entity_type'):
        if entity in ENTITY_QUARANTINE or entity in ENTITY_NEEDS_ARGS:
            continue
        x, y, z = plot(index)
        slot = index
        index += 1
        name = entity.removeprefix('minecraft:')
        tag = 'w2ent_' + name
        case_id = f'ent:{name}'
        uuid = f'[I;28672,0,0,{slot}]'
        checks = [f'execute if entity @e[type={entity},tag={tag},limit=1] run say A',
                  f'data get entity @e[type={entity},tag={tag},limit=1] Tags',
                  f'data get entity @e[type={entity},tag={tag},limit=1] Pos',
                  f'data get entity @e[type={entity},tag={tag},limit=1] UUID']
        cases.append((case_id,
                      [f'summon {entity} {x + 0.5} {y} {z + 0.5} '
                       f'{{UUID:{uuid},Tags:["{tag}"],NoAI:1b,NoGravity:1b,Silent:1b,'
                       'Invulnerable:1b,PersistenceRequired:1b}'],
                      checks))
    return cases


CASES = CASES + generated_cases()
CASE_INDEX = {case[0]: index for index, case in enumerate(CASES)}
BE_COUNT = sum(1 for case in CASES if case[0].startswith('be:'))
ENTITY_COUNT = sum(1 for case in CASES if case[0].startswith('ent:'))
GENERATED = {case[0]: case for case in CASES[len(PILOT_CASES):]}


# ---- typed SNBT --------------------------------------------------------

class SnbtError(ValueError):
    pass


def _skip(text, index):
    while index < len(text) and text[index] in ' \t\r\n':
        index += 1
    return index


def _parse_string(text, index, quote='"'):
    index += 1
    out = []
    while index < len(text):
        char = text[index]
        if char == '\\':
            index += 1
            escape = text[index]
            out.append({'n': '\n', 't': '\t', 'r': '\r', '"': '"', "'": "'", '\\': '\\'}.get(escape, escape))
            index += 1
        elif char == quote:
            return ''.join(out), index + 1
        else:
            out.append(char)
            index += 1
    raise SnbtError('unterminated string')


def _parse_value(text, index):
    index = _skip(text, index)
    if index >= len(text):
        raise SnbtError('missing value')
    char = text[index]
    if char == '{':
        return _parse_compound(text, index)
    if char == '[':
        return _parse_bracket(text, index)
    if char in '"\'':
        value, index = _parse_string(text, index, char)
        return ('str', value), index
    start = index
    while index < len(text) and text[index] not in ',]}':
        index += 1
    token = text[start:index].strip()
    if not token:
        raise SnbtError('empty value')
    if len(token) > 1 and token[-1] in 'bslfd':
        kind, number = token[-1], token[:-1]
        return (kind, int(number) if kind in 'bsl' else float(number)), index
    try:
        return ('i', int(token)), index
    except ValueError:
        return ('str', token), index


def _parse_compound(text, index):
    index += 1
    out = {}
    while True:
        index = _skip(text, index)
        if index >= len(text):
            raise SnbtError('unterminated compound')
        if text[index] == '}':
            return out, index + 1
        if text[index] == '"' or text[index] == "'":
            key, index = _parse_string(text, index, text[index])
        else:
            start = index
            while index < len(text) and text[index] != ':':
                index += 1
            key = text[start:index].strip()
        index = _skip(text, index)
        if index >= len(text) or text[index] != ':':
            raise SnbtError(f'missing ":" after {key!r}')
        value, index = _parse_value(text, index + 1)
        out[key] = value
        index = _skip(text, index)
        if index < len(text) and text[index] == ',':
            index += 1


def _parse_bracket(text, index):
    index += 1
    index = _skip(text, index)
    if index + 1 < len(text) and text[index] in 'BIL' and text[index + 1] == ';':
        kind = text[index]
        index = _skip(text, index + 2)
        if index < len(text) and text[index] == ']':
            return (kind, ()), index + 1
        values = []
        while True:
            value, index = _parse_value(text, index)
            if value[0] not in 'bsli':
                raise SnbtError(f'non-integer in {kind} array: {value!r}')
            values.append(value[1])
            index = _skip(text, index)
            if index < len(text) and text[index] == ',':
                index += 1
                continue
            if index < len(text) and text[index] == ']':
                return (kind, tuple(values)), index + 1
            raise SnbtError('unterminated array')
    values = []
    while True:
        index = _skip(text, index)
        if index < len(text) and text[index] == ']':
            return values, index + 1
        value, index = _parse_value(text, index)
        values.append(value)
        index = _skip(text, index)
        if index < len(text) and text[index] == ',':
            index += 1


def parse_snbt(text: str):
    value, index = _parse_value(text, 0)
    index = _skip(text, index)
    if index != len(text):
        raise SnbtError(f'trailing text at {index}: {text[index:index + 40]!r}')
    return value


def flatten(value, path=''):
    if isinstance(value, dict):
        for key in sorted(value):
            yield from flatten(value[key], f'{path}.{key}' if path else key)
    elif isinstance(value, list):
        for index, item in enumerate(value):
            yield from flatten(item, f'{path}[{index}]')
    else:
        yield path or '$', value


MASK = re.compile(r'(?:^|\.)(UUID|WorldUUID)$')


def record(value):
    return {path: item for path, item in flatten(value)}


def canon(line: str) -> str:
    line = line.strip()
    return re.sub(r'^(System chat: |\[Not Secure\] \[Server\] |\[Server\] )', '', line)


# ---- observations ------------------------------------------------------

def check_field(command):
    """The probe's requested field, so a scalar `$` keeps its name for scoping."""
    match = re.search(r'\bdata get (block|entity)\b', command)
    if not match:
        return 'presence'
    tokens = command[match.end():].split()
    if match.group(1) == 'block':
        rest = tokens[3:]
        return ' '.join(rest) or 'block'
    return ' '.join(tokens[1:]) or 'entity'


def evaluate(command, lines, expected_absent):
    text = [canon(line) for line in lines if canon(line)]
    if expected_absent:
        if any(ABSENT.search(line) for line in text):
            return ('absent',), None
        # `execute if` prints nothing when false; the marker proved the command ran.
        if not text and command.lstrip().startswith('execute '):
            return ('absent',), None
        return None, 'expected absence, got ' + repr(text[:2])
    if not text:
        return None, 'empty reply'
    for line in text:
        if REFUSED.search(line):
            return None, 'refused: ' + line[:160]
    for line in text:
        match = DATA.search(line)
        if match:
            try:
                return parse_snbt(match.group(1)), None
            except SnbtError as error:
                return None, f'unparsable data ({error}): ' + line[:160]
    return ('text', tuple(text)), None


def assert_cases(console, cases, stage):
    records, problems = {}, []
    for case_id, _, checks in cases:
        values = {}
        for check in checks:
            expected_absent = check.lstrip().startswith('!') or (case_id in NO_SAVE and stage == 'after')
            command = check.lstrip()[1:].strip() if check.lstrip().startswith('!') else check
            lines = console.run(command)
            value, problem = evaluate(command, lines, expected_absent)
            field = check_field(command)
            if problem:
                problems.append((case_id, field, problem))
                values[f'{field}/$'] = ('problem', problem)
                continue
            if field.endswith('UUID'):
                values[f'{field}/$'] = ('masked',)
                continue
            for path, item in record(value).items():
                leaf = path if path != '$' else field
                values[f'{field}/{path}'] = ('masked',) if MASK.search(leaf) else item
        records[case_id] = values
    return records, problems


# ---- world layout ------------------------------------------------------

def strips(cases):
    plots = [(case, *plot(CASE_INDEX[case[0]])) for case in cases]
    for start in range(0, len(plots), PLOTS_PER_STRIP):
        chunk = plots[start:start + PLOTS_PER_STRIP]
        x0 = min(item[1] for item in chunk) - 8
        x1 = max(item[1] for item in chunk) + 8
        chunks = (x1 >> 4) - (x0 >> 4) + 1
        blocks = x1 - x0 + 1
        if chunks > MAX_FORCELOAD_CHUNKS:
            raise SystemExit(f'strip needs {chunks} forceloaded chunks > {MAX_FORCELOAD_CHUNKS}')
        if blocks > MAX_FILL_BLOCKS:
            raise SystemExit(f'strip floor is {blocks} blocks > {MAX_FILL_BLOCKS}')
        yield {'cases': [item[0] for item in chunk], 'x0': x0, 'x1': x1,
               'chunks': chunks, 'blocks': blocks}


def wait_loaded(console, strip, timeout=180):
    probes = [f'execute if loaded {x} {PLOT_Y} {PLOT_Z}' for x in (strip['x0'], strip['x1'])]
    deadline = time.time() + timeout
    while time.time() < deadline:
        replies = [console.run(probe) for probe in probes]
        if all(any('Test passed' in line for line in reply) for reply in replies):
            return
        time.sleep(0.5)
    raise RuntimeError(f'chunks {strip["x0"]}..{strip["x1"]} never loaded')


def checked(console, command):
    """Run a setup command that must print a positive outcome and no refusal."""
    lines = console.run(command)
    text = [canon(line) for line in lines if canon(line)]
    if not text or any(REFUSED.search(line) for line in text):
        raise RuntimeError(f'refused: {command} -> {text[:2]}')
    return text


def prepare_strip(console, strip):
    checked(console, 'gamerule random_tick_speed 0')
    for rule in ('advance_time', 'advance_weather', 'spawn_mobs', 'spawn_monsters',
                 'spawn_wandering_traders', 'spawn_patrols', 'spawn_phantoms', 'raids'):
        checked(console, f'gamerule {rule} false')
    checked(console, 'tick freeze')
    checked(console, f'forceload add {strip["x0"]} {PLOT_Z} {strip["x1"]} {PLOT_Z}')
    wait_loaded(console, strip)
    checked(console, f'fill {strip["x0"]} {FLOOR_Y} {PLOT_Z} {strip["x1"]} {FLOOR_Y} {PLOT_Z} minecraft:bedrock')
    wait_loaded(console, strip)
    checked(console, 'time set 6000')
    checked(console, 'tick freeze')


SILENT_SETUP = re.compile(r'\bdata (modify|merge)\b')


def run_setup(console, cases):
    failures = []
    for case_id, setup, _ in cases:
        for command in setup:
            lines = console.run(command)
            text = [canon(line) for line in lines if canon(line)]
            silent = SILENT_SETUP.search(command)
            if (not text and not silent) or any(REFUSED.search(line) for line in text):
                failures.append((case_id, command, text[:2]))
                break
    if failures:
        raise RuntimeError('setup refused: ' + '; '.join(
            f'{case}: {command} -> {out}' for case, command, out in failures[:5]))


def fresh(path: Path):
    shutil.rmtree(path, ignore_errors=True)
    path.mkdir(parents=True)


def copy_world(source: Path, destination: Path):
    fresh(destination)
    shutil.copytree(source / 'world', destination / 'world')
    for lock in (destination / 'world').glob('session.lock'):
        lock.unlink()


def start_server(engine, binary, directory, name, world=None):
    esr.write_server_dir(directory)
    if world is not None:
        shutil.copytree(world, directory / 'world')
        for lock in (directory / 'world').glob('session.lock'):
            lock.unlink()
    command = (['java', '-Xmx2g', '-jar', str(SERVER), '--nogui'] if engine == 'java'
               else [binary, '--resources', str(lab.RESOURCES), '--dedicated', '--nogui'])
    server = esr.Server(command, directory, name)
    server.console('tick freeze')  # Sunrise applies this before its first tick; vanilla reads it after `Done`.
    server.wait_for(r'Done \(', timeout=600)
    console = esr.Console(server)
    deadline = time.time() + 60
    while time.time() < deadline:
        console.run('tick freeze')
        reply = console.run('tick query')
        if any('frozen' in line for line in reply):
            return server, console
        time.sleep(0.5)
    server.stop()
    raise RuntimeError(f'{engine}: the tick loop never froze')


# ---- persisted region NBT ----------------------------------------------

def dimension(world: Path):
    folder = world / 'dimensions' / 'minecraft' / 'overworld'
    return folder if folder.is_dir() else world


def region_index(world: Path):
    index = {'be': {}, 'entities': {}}
    root = dimension(world)
    for path in sorted((root / 'region').glob('r.*.*.mca')):
        for chunk in anvil_dump.region_chunks(str(path)).values():
            for be in chunk.get('block_entities', []):
                index['be'][(be.get('x'), be.get('y'), be.get('z'))] = be.get('id')
    for folder in (root / 'entities', root / 'region'):
        if not folder.is_dir():
            continue
        for path in sorted(folder.glob('r.*.*.mca')):
            for chunk in anvil_dump.region_chunks(str(path)).values():
                for entity in chunk.get('Entities', []):
                    uuid = entity.get('UUID')
                    if isinstance(uuid, tuple) and uuid[0] == 'I':
                        index['entities'][tuple(uuid[1])] = entity.get('id')
    return index


def region_identity(index, case_id):
    if case_id not in GENERATED:
        return {'id': 'not-applicable'}
    x, y, z = plot(CASE_INDEX[case_id])
    if case_id.startswith('be:'):
        return {'id': index['be'].get((x, y, z))}
    return {'id': index['entities'].get((28672, 0, 0, CASE_INDEX[case_id]))}


# ---- one engine, one run ----------------------------------------------

def run_roundtrip(work_root: Path, engine, binary, cases, label, keep=False):
    """Save, snapshot, reopen the snapshot and assert; both stages typed and validated."""
    work = work_root / f'{label}-{engine}'
    started = time.monotonic()
    server, console = start_server(engine, binary, work, f'{label}-{engine}-1')
    before, problems = {}, {'before': [], 'after': []}
    try:
        for strip in strips(cases):
            prepare_strip(console, strip)
            run_setup(console, strip['cases'])
            records, stage_problems = assert_cases(console, strip['cases'], 'before')
            before.update(records)
            problems['before'].extend(stage_problems)
        reply = console.run('save-all flush', timeout=300)
        if not any('Saved the game' in line for line in reply):
            raise RuntimeError(f'{engine}: save-all flush did not confirm: {reply[-5:]}')
        console.run('save-off')
        saved = work_root / f'{label}-{engine}-saved'
        copy_world(work, saved)
    finally:
        server.stop()
    if server.process.returncode != 0:
        raise RuntimeError(f'{engine}: server exited {server.process.returncode}')

    reopened = work_root / f'{label}-{engine}-reopen'
    server, console = start_server(engine, binary, reopened, f'{label}-{engine}-2', world=saved / 'world')
    after = {}
    try:
        for strip in strips(cases):
            console.run('tick freeze')
            console.run(f'forceload add {strip["x0"]} {PLOT_Z} {strip["x1"]} {PLOT_Z}')
            wait_loaded(console, strip)
            records, stage_problems = assert_cases(console, strip['cases'], 'after')
            after.update(records)
            problems['after'].extend(stage_problems)
    finally:
        server.stop()
    if server.process.returncode != 0:
        raise RuntimeError(f'{engine}: reopened server exited {server.process.returncode}')

    saved_index = region_index(saved / 'world')
    region = {case_id: region_identity(saved_index, case_id) for case_id, _, _ in cases
              if case_id in GENERATED}
    result = {'engine': engine, 'label': label, 'cases': [c[0] for c in cases],
              'before': before, 'after': after, 'problems': problems, 'region': region,
              'saved_world': str(saved) if keep else None,
              'elapsed': round(time.monotonic() - started, 2)}
    if not keep:
        # The three server directories are ~150 MB each; keeping every mode's copy fills /tmp.
        for path in (work, reopened, saved):
            shutil.rmtree(path, ignore_errors=True)
    return result


# ---- comparison --------------------------------------------------------

def leaf_of(key):
    field, _, path = key.partition('/')
    return path if path and path != '$' else field


def scoped(case_id, stage, field, whole_case=False):
    for prefix, issue in KNOWN.get(case_id, {}).get(stage, {}).items():
        if prefix == '$':
            if whole_case:
                return issue
        elif field == prefix or field.startswith(prefix + '.') or field.startswith(prefix + '['):
            return issue
    return None


def empty_record(values):
    return not values or all(isinstance(item, tuple) and item[:1] == ('problem',) for item in values.values())


def compare_engine(java, sunrise, selected):
    known, new = [], []
    for engine, result in (('java', java), ('sunrise', sunrise)):
        for case_id, _, _ in selected:
            if case_id in NO_SAVE:
                continue  # only its absence after a restart is observable
            before, after = result['before'].get(case_id, {}), result['after'].get(case_id, {})
            for key in sorted(set(before) | set(after)):
                if before.get(key) == after.get(key):
                    continue
                field = leaf_of(key)
                whole = empty_record(before) or empty_record(after)
                issue = scoped(case_id, f'{engine}.reopen', field, whole)
                (known if issue else new).append(
                    {'case': case_id, 'stage': f'{engine}.reopen', 'field': key,
                     'issue': issue, 'before': before.get(key), 'after': after.get(key)})
    for stage in ('before', 'after'):
        for case_id, _, _ in selected:
            left, right = java[stage].get(case_id, {}), sunrise[stage].get(case_id, {})
            for key in sorted(set(left) | set(right)):
                if left.get(key) == right.get(key):
                    continue
                field = leaf_of(key)
                whole = empty_record(left) or empty_record(right)
                issue = scoped(case_id, f'engine.{stage}', field, whole)
                (known if issue else new).append(
                    {'case': case_id, 'stage': f'engine.{stage}', 'field': key,
                     'issue': issue, 'java': left.get(key), 'sunrise': right.get(key)})
    return known, new


def compare_region(java, sunrise, selected):
    new = []
    for case_id in (case[0] for case in selected if case[0] in GENERATED):
        if case_id in NO_SAVE:
            continue
        expected = f'minecraft:{case_id.split(":", 1)[1]}'
        for engine, result in (('java', java), ('sunrise', sunrise)):
            identity = result['region'].get(case_id) or {}
            if identity.get('id') == expected:
                continue
            if identity.get('id') is None and scoped(case_id, f'{engine}.reopen', '$', True):
                continue
            new.append({'case': case_id, 'stage': f'{engine}.region', 'field': '$',
                        'expected': expected, 'saved': identity.get('id')})
    return new


def compare_problems(java, sunrise):
    """Every refused or unparsable observation fails unless that exact field is scoped known."""
    known, new = [], []
    for engine, result in (('java', java), ('sunrise', sunrise)):
        for stage in ('before', 'after'):
            for case_id, field, reason in result['problems'].get(stage, []):
                stage_key = f'engine.{stage}' if engine == 'java' else f'{engine}.{stage}'
                issue = scoped(case_id, stage_key, field)
                row = {'case': case_id, 'stage': stage_key, 'field': field,
                       'issue': issue, 'reason': reason}
                (known if issue else new).append(row)
    return known, new


# ---- main --------------------------------------------------------------

def resolve_binary(value):
    if value:
        return Path(os.path.abspath(value))
    return esr.sunrise_binary(argparse.Namespace(binary=None))


def select_cases(args):
    if args.only is not None:
        ids = [item.strip() for item in args.only.split(',') if item.strip()]
        if not ids:
            raise SystemExit('--only names no case')
        unknown = [item for item in ids if item not in CASE_INDEX]
        if unknown:
            raise SystemExit(f'--only has unknown cases: {unknown[:5]}')
        return [case for case in CASES if case[0] in set(ids)]
    return list(CASES) if args.scale else list(PILOT_CASES)


def sample_cases(selected, size):
    if size <= 0:
        raise SystemExit('--sample must be positive')
    if size >= len(selected):
        return list(selected)
    stride = len(selected) / size
    return [selected[int(index * stride)] for index in range(size)]


def neutrality(work_root, binary, sample, keep=False):
    failures, problems = [], []
    for engine in ('java', 'sunrise'):
        runs = {}
        runs['alone'] = {}
        for case in sample:
            result = run_roundtrip(work_root, engine, binary, [case], f'neutral-alone-{case[0]}-{engine}', keep=keep)
            runs['alone'][case[0]] = (result['before'][case[0]], result['after'][case[0]])
            collect_problems(problems, engine, 'alone', result)
        for mode, cases in (('batched', sample), ('shuffled', list(reversed(sample)))):
            result = run_roundtrip(work_root, engine, binary, cases, f'neutral-{mode}-{engine}', keep=keep)
            runs[mode] = {case[0]: (result['before'][case[0]], result['after'][case[0]])
                          for case in cases}
            collect_problems(problems, engine, mode, result)
        for case in sample:
            case_id = case[0]
            values = [runs[mode].get(case_id) for mode in ('alone', 'batched', 'shuffled')]
            if not (values[0] == values[1] == values[2]):
                failures.append({'engine': engine, 'case': case_id,
                                 'alone': values[0], 'batched': values[1], 'shuffled': values[2]})
    failures.extend(row for row in problems if not row['issue'])
    return failures, problems


def collect_problems(rows, engine, mode, result):
    for stage in ('before', 'after'):
        for case_id, field, reason in result['problems'].get(stage, []):
            stage_key = f'engine.{stage}' if engine == 'java' else f'{engine}.{stage}'
            rows.append({'engine': engine, 'mode': mode, 'case': case_id, 'stage': stage_key,
                         'field': field, 'reason': reason, 'issue': scoped(case_id, stage_key, field)})


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--scale', action='store_true', help='the generated block-entity/entity surface too')
    parser.add_argument('--only', help='comma-separated case ids (rejects empty or unknown selections)')
    parser.add_argument('--neutrality', action='store_true', help='Alone/Batched/Shuffled proof on both engines')
    parser.add_argument('--sample', type=int, default=10, help='neutrality sample size')
    parser.add_argument('--binary', type=Path, help='a built sunrise-client (default: cargo build --profile fast)')
    parser.add_argument('--work-dir', type=Path, help=f'run directory (default: a fresh one under {RUN})')
    parser.add_argument('--keep', action='store_true', help='keep the run directory')
    args = parser.parse_args(argv)
    selected = select_cases(args)
    sample = sample_cases(selected, args.sample)
    binary = resolve_binary(args.binary)
    if not binary.exists():
        sys.exit(f'no sunrise binary: {binary}')
    base = Path(args.work_dir) if args.work_dir else RUN
    base.mkdir(parents=True, exist_ok=True)
    work_root = Path(tempfile.mkdtemp(prefix='anvil-', dir=str(base)))
    provenance = {'sunrise_binary': str(binary), 'sunrise_sha256': lab.digest(binary, 'sha256'),
                  'server_jar': str(SERVER), 'server_sha1': lab.digest(SERVER, 'sha1')}
    report = {'domain': 'anvil', 'claim': 'same-engine restart smoke; test_save_roundtrip_parity.py is authoritative',
              'provenance': provenance, 'scale': args.scale, 'cases': [c[0] for c in selected],
              'sample_cases': [c[0] for c in sample],
              'strips': [{'x0': s['x0'], 'x1': s['x1'], 'chunks': s['chunks'], 'blocks': s['blocks'],
                          'cases': [c[0] for c in s['cases']]} for s in strips(selected)]}
    failures = 0
    try:
        try:
            java = run_roundtrip(work_root, 'java', None, selected, 'scale', keep=args.keep)
            sunrise = run_roundtrip(work_root, 'sunrise', binary, selected, 'scale', keep=args.keep)
            known, new = compare_engine(java, sunrise, selected)
            known_problems, unknown_problems = compare_problems(java, sunrise)
            region_new = compare_region(java, sunrise, selected)
        except (RuntimeError, AssertionError) as error:
            print('FAIL:', error)
            return 1
        report.update({'known': known, 'known_problems': known_problems,
                       'unknown_problems': unknown_problems, 'new_differences': new + region_new,
                       'region_findings': region_new,
                       'timings': {'java': java['elapsed'], 'sunrise': sunrise['elapsed']}})
        failures += len(new) + len(region_new) + len(unknown_problems)
        if args.neutrality:
            try:
                report['neutrality'], report['neutrality_problems'] = neutrality(work_root, binary, sample, args.keep)
            except (RuntimeError, AssertionError) as error:
                print('FAIL:', error)
                return 1
            failures += len(report['neutrality'])
        out = work_root / 'anvil-report.json'
        out.write_text(json.dumps(report, indent=2, default=str) + '\n', encoding='utf-8')
        print(json.dumps({key: report[key] for key in ('claim', 'timings') if key in report}, indent=2))
        print('cases:', len(selected), 'block entities:', BE_COUNT, 'entities:', ENTITY_COUNT)
        print('known divergences:', len(known), sorted({item['case'] for item in known}))
        print('problems:', len(known_problems) + len(unknown_problems),
              'unknown:', len(unknown_problems))
        for item in unknown_problems[:20]:
            print(' PROBLEM', item)
        print('new divergences:', len(new) + len(region_new))
        for item in (new + region_new)[:20]:
            print(' DIFF', item)
        if args.neutrality:
            unknown = [row for row in report['neutrality_problems'] if not row['issue']]
            print('neutrality failures:', len(report['neutrality']),
                  'problems:', len(report['neutrality_problems']), 'unknown:', len(unknown))
            for row in unknown[:20]:
                print(' PROBLEM', row)
        print('report:', out)
    finally:
        if not args.keep:
            shutil.rmtree(work_root, ignore_errors=True)
    return 1 if failures else 0


if __name__ == '__main__':
    sys.exit(main())
