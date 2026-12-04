#!/usr/bin/env python3
"""Domain 2 (scaled): inject every serverbound play packet and compare vanilla's exact outcome.

Each matrix entry declares its ingress (decode status and delivery), its preconditions
(probes that must hold before the injection on both engines), and its expected
postcondition: the named probes that must change, or the refusal (no probe changes)
and the outbound reply that must appear or stay absent. A case whose effect the
harness cannot observe is classified as codec-smoke and is never counted as
behavioural parity.
"""
from __future__ import annotations

import argparse
import json
import os
import random
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import lab  # noqa: E402

RUN = Path(os.environ.get('SUNRISE_PACKET_RUN_DIR', ROOT / '.local' / 'wave2' / 'packets'))
DRIVER = ROOT / 'tools' / 'test_command_exec_parity.py'
IDS_RS = ROOT / 'crates' / 'sunrise-protocol' / 'src' / 'ids.rs'
SCRATCH = []
LAYOUT = {}


def scratch(label):
    """A unique per-run directory, so no run deletes another run's files."""
    path = Path(tempfile.mkdtemp(prefix=f'{label}-', dir=RUN))
    SCRATCH.append(path)
    return path


def default_binary():
    """Cargo's fast sunrise-client, so no machine-specific path is committed."""
    metadata = json.loads(subprocess.check_output(
        ['cargo', 'metadata', '--no-deps', '--format-version', '1'], cwd=ROOT, text=True))
    name = 'sunrise-client.exe' if sys.platform == 'win32' else 'sunrise-client'
    return Path(metadata['target_directory']) / 'fast' / name


def head():
    """The commit the run is attributable to."""
    try:
        return subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=ROOT, text=True).strip()
    except (OSError, subprocess.CalledProcessError):
        return None


def inventory():
    """The serverbound play name table, read from the protocol crate."""
    text = IDS_RS.read_text(encoding='utf-8')
    start = text.index('pub mod serverbound', text.index('pub mod play'))
    names = text.index('pub const NAMES', start)
    body = text[names:text.index('];', names)]
    return re.findall(r'"([a-z0-9_]+)"', body)


PACKETS = inventory()


def varint(value: int) -> bytes:
    out = bytearray()
    value &= 0xFFFFFFFF
    while True:
        part = value & 0x7F
        value >>= 7
        if value:
            out.append(part | 0x80)
        else:
            out.append(part)
            return bytes(out)


def string(value: str) -> bytes:
    data = value.encode('utf-8')
    return varint(len(data)) + data


def packed_pos(x: int, y: int, z: int) -> bytes:
    value = ((x & 0x3FFFFFF) << 38) | ((z & 0x3FFFFFF) << 12) | (y & 0xFFF)
    return struct.pack('>q', value)


def double(value: float) -> bytes:
    return struct.pack('>d', value)


def flt(value: float) -> bytes:
    return struct.pack('>f', value)


def boolean(value: bool) -> bytes:
    return bytes([1 if value else 0])


def player_flags(label='state'):
    return {'op': 'player_flags', 'label': label}


def teleport_state(label='state'):
    return {'op': 'teleport_state', 'label': label}


def movement_state(label='state'):
    return {'op': 'movement_state', 'label': label}


def cmd(text, record=True):
    return {'op': 'cmd', 'cmd': text, 'record': record}


def packet(name, payload: bytes, extra=None, perm_level=None, record=True):
    pid = PACKETS.index(name)
    op = {'op': 'packet_inject', 'name': name, 'payload_hex': payload.hex(), 'id': pid}
    op.update(extra or {})
    if perm_level is not None:
        op['perm_level'] = perm_level
    if not record:
        op['record'] = False
    return op


def use_block(x, y, z, face=1):
    return {'op': 'use_block', 'pos': [x, y, z], 'face': face}


def menu_state(label):
    return {'op': 'menu_state', 'label': label, 'extended': True}


def craft_menu_state(label):
    return {'op': 'craft_menu_state', 'label': label}


def merchant_state(label):
    return {'op': 'merchant_state', 'label': label}


def lock_state():
    return {'op': 'lock_state'}


def place_player(x, y, z, yaw=0.0, pitch=0.0):
    return {'op': 'place_player', 'pos': [x, y, z], 'yaw': yaw, 'pitch': pitch}


def teleport_challenge(x, y, z, yaw=0.0, pitch=0.0):
    return {'op': 'teleport_challenge', 'pos': [x, y, z], 'yaw': yaw, 'pitch': pitch}


def use_entity(uuid):
    return {'op': 'use_entity', 'entity_uuid': uuid}


def boat_state(label):
    return {'op': 'boat_state', 'label': label}


def container_click(slot, button=0, mode=0, window='open', state='current', record=True):
    payload = (varint(0) + varint(0) + struct.pack('>h', slot) + bytes([button])
               + varint(mode) + varint(0) + boolean(False))
    extra = {}
    if window:
        extra['window'] = window
    if state:
        extra['state_id'] = state
    return packet('container_click', payload, extra, record=record)


def tick_end(record=False):
    return packet('client_tick_end', b'', record=record)


POS = packed_pos(8, 229, 8)
# Fixed UUIDs keep the summoned target's network id resolvable on both engines.
ATTACK_UUID = [1, 2, 3, 4]
MINECART_UUID = [1, 2, 3, 5]
SHEEP_UUID = [1, 2, 3, 6]
BOAT_UUID = [1, 2, 3, 7]
VILLAGER_UUID = [1, 2, 3, 8]
SPECTATE_UUID = [1, 2, 3, 9]
TAG_QUERY_UUID = [1, 2, 3, 10]
PICK_ENTITY_UUID = [1, 2, 3, 11]

# Probes every case runs before and after the injection. `flags` owns the game
# mode and abilities, so a mode or privilege leak cannot pass unseen.
BASE_PROBES = [
    ('pos', cmd('/data get entity @s Pos')),
    ('held', cmd('/data get entity @s SelectedItem.id')),
    ('flags', player_flags('state')),
]

# Extra probes at permission 0, so the pass also covers state outside the packet's own.
PERM0_LEAK_PROBES = [
    ('leak_difficulty', cmd('/difficulty')),
    ('leak_rule', cmd('/gamerule keep_inventory')),
]


def zombie(uuid=ATTACK_UUID, tag='w2pkt'):
    return cmd(f'/summon minecraft:zombie 9.5 230 8.5 {{Tags:["{tag}"],'
               f'UUID:[I;{",".join(str(word) for word in uuid)}],'
               'NoAI:1b,NoGravity:1b,Invulnerable:0b,PersistenceRequired:1b,Health:20f}')


def sheared_sheep():
    return cmd('/summon minecraft:sheep 9.5 230 8.5 {Tags:["w2pkt"],UUID:[I;1,2,3,6],'
               'NoAI:1b,NoGravity:1b,PersistenceRequired:1b,Sheared:0b}')


def boat_setup():
    return [cmd('/kill @e[type=!player]'),
            cmd('/summon minecraft:oak_boat 9.5 229 8.5 {Tags:["w2pkt"],UUID:[I;1,2,3,7],NoGravity:1b}'),
            {'op': 'tick', 'n': 1}, packet('player_loaded', b'', record=False),
            use_entity(BOAT_UUID), {'op': 'clear_teleport'}, {'op': 'tick', 'n': 3}]


# name -> one declaration of ingress, preconditions and postcondition.
#   probes      (label, op) run before and after; (label, before, after) run one per side
#   prelude     ops after setup and before the before probes
#   preconditions {label: expected subrecord} must hold before the injection on both engines
#   witness     probe labels that must change, or {perm: labels}; [] means it must not change
#   reply       {perm: clientbound name} that must appear, or None that must stay absent
#   post        {perm: {label: expected subrecord}} checked after the injection on both engines
CASES = {
    'accept_teleportation': dict(
        payload=varint(0) + double(9.5) + double(230) + double(8.5) + flt(0) + flt(0),
        extra={'teleport_id': 'pending'},
        prelude=[teleport_challenge(9.5, 230, 8.5)],
        probes=[('teleport', teleport_state('state'))],
        preconditions={'teleport': {'state': {'awaiting': True}}},
        witness=['teleport'],
        post={0: {'teleport': {'state': {'awaiting': False}}},
              4: {'teleport': {'state': {'awaiting': False}}}}),
    'attack': dict(
        setup=[cmd('/kill @e[type=!player]'), zombie(ATTACK_UUID), {'op': 'tick', 'n': 1},
               place_player(8.5, 230, 8.5), {'op': 'clear_teleport'}],
        payload=b'',
        extra={'entity_uuid': ATTACK_UUID},
        probes=[('health', cmd('/execute if entity @e[tag=w2pkt,limit=1,nbt={Health:20f}]'))],
        preconditions={'health': {'results': [[True, 1]]}},
        witness=['health']),
    'block_entity_tag_query': dict(
        setup=[cmd('/setblock 8 229 8 minecraft:chest'
                   '{Items:[{Slot:0b,id:"minecraft:diamond",count:2}]}')],
        payload=varint(1) + POS,
        probes=[('items', cmd('/data get block 8 229 8 Items')),
                ('chest', cmd('/execute if block 8 229 8 minecraft:chest'))],
        preconditions={'chest': {'results': [[True, 1]]}},
        witness=[],
        reply={0: None, 4: 'tag_query'}),
    'bundle_item_selected': dict(
        setup=[cmd('/clear @s'),
               cmd('/item replace entity @s hotbar.0 with minecraft:bundle'
                   '[bundle_contents=[{id:"minecraft:stone",count:1},{id:"minecraft:diamond",count:1}]]')],
        payload=varint(36) + varint(0),
        probes=[('inventory', cmd('/data get entity @s Inventory')),
                ('bundle', cmd('/execute if items entity @s hotbar.0 minecraft:bundle'))],
        preconditions={'bundle': {'results': [[True, 1]]}}),
    'change_difficulty': dict(
        setup=[cmd('/difficulty easy')],
        payload=varint(2),
        probes=[('difficulty', cmd('/difficulty'))],
        witness=['difficulty']),
    'change_game_mode': dict(
        setup=[cmd('/gamemode creative')],
        payload=varint(0),
        preconditions={'flags': {'state': {'game_mode': 1, 'instabuild': True, 'may_fly': True}}},
        # Vanilla refuses a non-op's mode change and keeps creative abilities; so must Sunrise.
        post={0: {'flags': {'state': {'game_mode': 1, 'instabuild': True, 'may_fly': True}}},
              4: {'flags': {'state': {'game_mode': 0, 'instabuild': False, 'may_fly': False}}}},
        witness=['flags']),
    'chat_ack': dict(payload=varint(0)),
    'chat_command': dict(
        setup=[cmd('/setblock 8 229 8 minecraft:air')],
        payload=string('setblock 8 229 8 minecraft:gold_block'),
        probes=[('block', cmd('/execute if block 8 229 8 minecraft:gold_block'))],
        witness={0: [], 4: ['block']}),
    'chunk_batch_received': dict(payload=flt(1.0)),
    'client_command': dict(
        payload=varint(2),
        witness=[],
        reply={0: None, 4: 'game_rule_values'}),
    'client_tick_end': dict(
        setup=[place_player(8.5, 229, 8.5), {'op': 'clear_teleport'}, {'op': 'tick', 'n': 1},
               packet('move_player_pos', double(9.5) + double(229) + double(8.5) + bytes([1]),
                      record=False),
               tick_end()],
        payload=b'',
        probes=[('movement', movement_state('state')), ('teleport', teleport_state('state'))],
        preconditions={'movement': {'state': {'known_movement': [1.0, 0.0, 0.0],
                                              'received_position': False}},
                       'teleport': {'state': {'awaiting': False}}},
        witness=['movement'],
        post={0: {'movement': {'state': {'known_movement': [0.0, 0.0, 0.0]}}},
              4: {'movement': {'state': {'known_movement': [0.0, 0.0, 0.0]}}}}),
    'client_information': dict(
        payload=string('en_us') + bytes([8]) + varint(0) + boolean(True) + bytes([0x7F])
        + varint(1) + boolean(False) + boolean(True) + varint(0)),
    'command_suggestion': dict(
        setup=[cmd('/setblock 8 229 8 minecraft:air')],
        payload=varint(4) + string('/setblock 8 229 8 minecraft:gold_block')),
    'container_button_click': dict(
        payload=varint(0) + varint(0)),
    'container_click': dict(
        setup=[cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:stone 3')],
        payload=varint(0) + varint(0) + struct.pack('>h', 36) + bytes([0]) + varint(1)
        + varint(0) + boolean(False),
        extra={'state_id': 'current'},
        probes=[('inventory', cmd('/data get entity @s Inventory')),
                ('stone', cmd('/execute if items entity @s hotbar.0 minecraft:stone'))],
        preconditions={'stone': {'results': [[True, 3]]}},
        witness=['inventory']),
    'container_close': dict(
        setup=[cmd('/setblock 8 229 8 minecraft:chest'), use_block(8, 229, 8)],
        payload=varint(0),
        extra={'window': 'open'},
        probes=[('menu', menu_state('before'), menu_state('after'))],
        preconditions={'menu': {'state': {'own_slots': 27}}},
        witness=['menu'],
        post={0: {'menu': {'state': {'own_slots': 0}}},
              4: {'menu': {'state': {'own_slots': 0}}}}),
    'container_slot_state_changed': dict(
        setup=[cmd('/setblock 8 229 8 minecraft:crafter'), use_block(8, 229, 8),
               {'op': 'tick', 'n': 1}],
        payload=varint(0) + varint(0) + boolean(False),
        extra={'window': 'open', 'window_index': 1},
        probes=[('block', cmd('/data get block 8 229 8 disabled_slots')),
                ('crafter', cmd('/execute if block 8 229 8 minecraft:crafter'))],
        preconditions={'crafter': {'results': [[True, 1]]}},
        witness=['block']),
    'cookie_response': dict(payload=string('minecraft:wave2') + boolean(False)),
    'debug_subscription_request': dict(payload=varint(0)),
    'edit_book': dict(
        setup=[cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:writable_book 1')],
        payload=varint(0) + varint(1) + string('wave2 page') + boolean(False),
        probes=[('item', cmd('/data get entity @s SelectedItem.components')),
                ('book', cmd('/execute if items entity @s hotbar.0 minecraft:writable_book'))],
        preconditions={'book': {'results': [[True, 1]]}},
        witness=['item']),
    'entity_tag_query': dict(
        setup=[zombie(TAG_QUERY_UUID)],
        payload=varint(1) + varint(0),
        extra={'entity_uuid': TAG_QUERY_UUID, 'target_id_varint': 1},
        probes=[('health', cmd('/data get entity @e[tag=w2pkt,limit=1] Health')),
                ('zombie', cmd('/execute if entity @e[tag=w2pkt,limit=1]'))],
        preconditions={'zombie': {'results': [[True, 1]]}},
        witness=[],
        reply={0: None, 4: 'tag_query'}),
    'interact': dict(
        setup=[cmd('/kill @e[type=!player]'), sheared_sheep(), {'op': 'tick', 'n': 1},
               cmd('/clear @s'), cmd('/item replace entity @s weapon.mainhand with minecraft:shears 1'),
               place_player(8.5, 230, 8.5), {'op': 'clear_teleport'}],
        payload=bytes([0, 0]) + boolean(False),
        extra={'entity_uuid': SHEEP_UUID},
        probes=[('sheared', cmd('/data get entity @e[tag=w2pkt,limit=1] Sheared')),
                ('sheep', cmd('/execute if entity @e[tag=w2pkt,limit=1,nbt={Sheared:0b}]'))],
        preconditions={'sheep': {'results': [[True, 1]]}},
        witness=['sheared']),
    # jigsaw.generate needs a template pool the fixture cannot declare; decode only here.
    'jigsaw_generate': dict(
        setup=[cmd('/setblock 8 229 8 minecraft:jigsaw')],
        payload=POS + varint(1) + boolean(False)),
    'keep_alive': dict(payload=struct.pack('>q', 1)),
    'lock_difficulty': dict(
        setup=[cmd('/difficulty normal')],
        payload=boolean(True),
        probes=[('lock', lock_state()), ('difficulty', cmd('/difficulty'))],
        preconditions={'lock': {'state': {'locked': False}}},
        witness=['lock'],
        post={0: {'lock': {'state': {'locked': False}}},
              4: {'lock': {'state': {'locked': True}}}}),
    'move_player_pos': dict(
        setup=[place_player(8.5, 229, 8.5), {'op': 'clear_teleport'},
               {'op': 'tick', 'n': 1}, tick_end()],
        payload=double(9.5) + double(229) + double(8.5) + bytes([1]),
        witness=['pos']),
    'move_player_pos_rot': dict(
        setup=[place_player(8.5, 229, 8.5), {'op': 'clear_teleport'},
               {'op': 'tick', 'n': 1}, tick_end()],
        payload=double(9.5) + double(229) + double(8.5) + flt(90) + flt(10) + bytes([1]),
        probes=[('rot', cmd('/data get entity @s Rotation'))],
        witness=['pos', 'rot']),
    'move_player_rot': dict(
        setup=[place_player(8.5, 229, 8.5), {'op': 'clear_teleport'},
               {'op': 'tick', 'n': 1}, tick_end()],
        payload=flt(90) + flt(10) + bytes([1]),
        probes=[('rot', cmd('/data get entity @s Rotation'))],
        witness=['rot']),
    'move_player_status_only': dict(
        setup=[place_player(8.5, 229, 8.5), {'op': 'clear_teleport'},
               {'op': 'tick', 'n': 1},
               packet('move_player_status_only', bytes([0]), record=False)],
        payload=bytes([1]),
        probes=[('movement', movement_state('state'))],
        preconditions={'movement': {'state': {'on_ground': False}}},
        witness=['movement'],
        post={0: {'movement': {'state': {'on_ground': True}}},
              4: {'movement': {'state': {'on_ground': True}}}}),
    'move_vehicle': dict(
        setup=boat_setup(),
        payload=double(10.5) + double(229) + double(8.5) + flt(0) + flt(0) + boolean(True),
        probes=[('boat_pos', cmd('/data get entity @e[tag=w2pkt,limit=1] Pos')),
                ('boat', boat_state('state'))],
        preconditions={'boat': {'state': {'riding': True}}},
        witness=['boat_pos']),
    'paddle_boat': dict(
        setup=boat_setup(),
        payload=boolean(True) + boolean(False),
        probes=[('boat', boat_state('state'))],
        preconditions={'boat': {'state': {'riding': True, 'paddling': [False, False]}}},
        after=[{'op': 'tick', 'n': 1}],
        witness=['boat']),
    'pick_item_from_block': dict(
        # A survival pick only selects a stack the player already has; a creative one adds it.
        setup=[cmd('/clear @s'), cmd('/setblock 8 229 8 minecraft:stone'),
               cmd('/item replace entity @s hotbar.1 with minecraft:stone 1'),
               place_player(8.5, 230, 8.5), {'op': 'clear_teleport'}],
        payload=POS + boolean(False),
        witness=['held']),
    'pick_item_from_entity': dict(
        setup=[cmd('/kill @e[type=!player]'), zombie(PICK_ENTITY_UUID), {'op': 'tick', 'n': 1},
               cmd('/clear @s'), cmd('/item replace entity @s hotbar.1 with minecraft:zombie_spawn_egg 1')],
        payload=boolean(False),
        extra={'entity_uuid': PICK_ENTITY_UUID},
        witness=['held']),
    'ping_request': dict(
        payload=struct.pack('>q', 1),
        witness=[],
        reply={0: 'pong_response', 4: 'pong_response'}),
    'place_recipe': dict(
        setup=[cmd('/clear @s')],
        payload=varint(0) + varint(0) + boolean(False)),
    'player_abilities': dict(
        payload=bytes([2]),
        preconditions={'flags': {'state': {'flying': False}}},
        witness={0: [], 4: ['flags']},
        post={4: {'flags': {'state': {'flying': True}}}}),
    'player_action': dict(
        setup=[cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:stone 5'),
               place_player(8.5, 230, 8.5), {'op': 'clear_teleport'}],
        payload=varint(4) + POS + bytes([0]) + varint(1),
        probes=[('stone', cmd('/execute if items entity @s hotbar.0 minecraft:stone'))],
        preconditions={'stone': {'results': [[True, 5]]}},
        witness=['held']),
    'player_command': dict(
        setup=[place_player(8.5, 230, 8.5), {'op': 'clear_teleport'}, cmd('/clear @s')],
        payload=varint(1) + varint(1) + varint(0),
        preconditions={'flags': {'state': {'sprinting': False}}},
        witness=['flags'],
        post={0: {'flags': {'state': {'sprinting': True}}},
              4: {'flags': {'state': {'sprinting': True}}}}),
    'player_input': dict(
        setup=[place_player(8.5, 230, 8.5), {'op': 'clear_teleport'}, cmd('/clear @s'),
               packet('player_loaded', b'', record=False)],
        payload=bytes([0x20]),
        preconditions={'flags': {'state': {'sneaking': False}}},
        witness=['flags'],
        post={0: {'flags': {'state': {'sneaking': True}}},
              4: {'flags': {'state': {'sneaking': True}}}}),
    'player_loaded': dict(payload=b''),
    'pong': dict(payload=struct.pack('>i', 1)),
    'punch': dict(
        setup=[cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:diamond_sword 1'),
               cmd('/item replace entity @s weapon.mainhand with minecraft:diamond_sword 1')],
        payload=b''),
    'recipe_book_change_settings': dict(payload=varint(0) + boolean(True) + boolean(False)),
    'recipe_book_seen_recipe': dict(payload=varint(0)),
    'rename_item': dict(
        setup=[cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:stone 1'),
               cmd('/setblock 8 229 8 minecraft:anvil'), cmd('/xp add @s 5 levels'),
               use_block(8, 229, 8), container_click(30, record=False), container_click(0, record=False)],
        payload=string('wave2'),
        probes=[('inventory', cmd('/data get entity @s Inventory')),
                ('menu', menu_state('open'))],
        preconditions={'menu': {'state': {'own_slots': 3}}},
        after=[{'op': 'tick', 'n': 1}, container_click(2, record=False), {'op': 'tick', 'n': 1},
               container_click(30, record=False), {'op': 'tick', 'n': 1}],
        witness=['inventory']),
    # The play handler only disconnects for DECLINED on a required pack; that guard is on
    # the connection thread, which the hub ingress cannot reach, so only the body is checked.
    'resource_pack': dict(payload=bytes(16) + varint(1)),
    'seen_advancements': dict(payload=varint(1)),
    'select_trade': dict(
        setup=[cmd('/kill @e[type=!player]'),
               cmd('/summon minecraft:villager 9.5 230 8.5 {Tags:["w2pkt"],UUID:[I;1,2,3,8],'
                   'NoAI:1b,NoGravity:1b,PersistenceRequired:1b,VillagerData:{profession:"minecraft:librarian",'
                   'level:2,type:"minecraft:plains"},Offers:{Recipes:[{buy:{id:"minecraft:paper",count:1},'
                   'sell:{id:"minecraft:emerald",count:1},maxUses:12,xp:1}]}}'),
               {'op': 'tick', 'n': 3}, cmd('/item replace entity @s hotbar.0 with minecraft:paper 16'),
               packet('player_loaded', b'', record=False), use_entity(VILLAGER_UUID),
               {'op': 'tick', 'n': 3}],
        payload=varint(0),
        probes=[('merchant', merchant_state('state')),
                ('villager', cmd('/execute if entity @e[tag=w2pkt,limit=1]'))],
        preconditions={'villager': {'results': [[True, 1]]}},
        witness=['merchant']),
    'set_beacon': dict(
        setup=[cmd('/setblock 8 229 8 minecraft:beacon'), use_block(8, 229, 8)],
        payload=boolean(False) + boolean(False)),
    'set_carried_item': dict(
        setup=[cmd('/clear @s'), cmd('/item replace entity @s hotbar.3 with minecraft:emerald 5')],
        payload=struct.pack('>h', 3),
        witness=['held']),
    'set_command_block': dict(
        setup=[cmd('/setblock 8 229 8 minecraft:command_block{Command:"say before"}')],
        payload=POS + string('say wave2') + varint(0) + bytes([0]),
        probes=[('block', cmd('/data get block 8 229 8 Command')),
                ('present', cmd('/execute if block 8 229 8 minecraft:command_block'))],
        preconditions={'present': {'results': [[True, 1]]}},
        witness=['block']),
    'set_command_minecart': dict(
        setup=[cmd('/kill @e[type=!player]'),
               cmd('/summon minecraft:command_block_minecart 9.5 230 8.5 {Tags:["w2pkt"],'
                   'UUID:[I;1,2,3,5],Command:"say before"}'),
               {'op': 'tick', 'n': 1}],
        payload=string('say wave2') + boolean(True),
        extra={'entity_uuid': MINECART_UUID},
        probes=[('entity', cmd('/data get entity @e[tag=w2pkt,limit=1] Command')),
                ('present', cmd('/execute if entity @e[tag=w2pkt,limit=1]'))],
        preconditions={'present': {'results': [[True, 1]]}},
        witness=['entity']),
    'set_creative_mode_slot': dict(
        setup=[cmd('/item replace entity @s hotbar.0 with minecraft:stone 3')],
        payload=struct.pack('>h', 36) + boolean(False),
        probes=[('inventory', cmd('/data get entity @s Inventory'))],
        witness={0: [], 4: ['inventory']}),
    'set_game_rule': dict(
        setup=[cmd('/gamerule keep_inventory false')],
        payload=varint(1) + string('minecraft:keep_inventory') + string('true'),
        probes=[('rule', cmd('/gamerule keep_inventory'))],
        witness=['rule']),
    'set_jigsaw_block': dict(
        setup=[cmd('/setblock 8 229 8 minecraft:jigsaw')],
        payload=POS + string('minecraft:wave2') + string('minecraft:wave2') + string('minecraft:empty')
        + string('minecraft:stone') + string('aligned') + varint(0) + varint(0),
        probes=[('name', cmd('/data get block 8 229 8 name')),
                ('present', cmd('/execute if block 8 229 8 minecraft:jigsaw'))],
        preconditions={'present': {'results': [[True, 1]]}},
        witness=['name']),
    'set_structure_block': dict(
        setup=[cmd('/setblock 8 229 8 minecraft:structure_block{mode:"DATA"}')],
        payload=POS + varint(0) + varint(0) + string('minecraft:wave2') + bytes([0, 0, 0])
        + bytes([1, 1, 1]) + varint(0) + varint(0) + string('') + flt(1.0)
        + varint(0) + bytes([0]),
        probes=[('name', cmd('/data get block 8 229 8 name')),
                ('present', cmd('/execute if block 8 229 8 minecraft:structure_block'))],
        preconditions={'present': {'results': [[True, 1]]}},
        witness=['name']),
    'set_test_block': dict(
        setup=[cmd('/setblock 8 229 8 minecraft:test_block')],
        payload=POS + varint(0) + string('wave2'),
        probes=[('message', cmd('/data get block 8 229 8 message')),
                ('present', cmd('/execute if block 8 229 8 minecraft:test_block'))],
        preconditions={'present': {'results': [[True, 1]]}},
        witness=['message']),
    'sign_update': dict(
        setup=[cmd('/setblock 8 229 8 minecraft:oak_sign'), use_block(8, 229, 8)],
        payload=POS + string('wave2') + string('line two') + string('') + string('') + boolean(True),
        probes=[('text', cmd('/data get block 8 229 8 front_text')),
                ('present', cmd('/execute if block 8 229 8 minecraft:oak_sign'))],
        preconditions={'present': {'results': [[True, 1]]}},
        witness=['text']),
    'spectator_action': dict(payload=varint(0)),
    'teleport_to_entity': dict(
        setup=[cmd('/kill @e[type=!player]'),
               cmd('/summon minecraft:sheep 12.5 229.5 6.5 {Tags:["w2pkt"],UUID:[I;1,2,3,9],'
                   'NoAI:1b,NoGravity:1b,PersistenceRequired:1b}'),
               {'op': 'tick', 'n': 1}, cmd('/gamemode spectator')],
        payload=struct.pack('>4i', *SPECTATE_UUID),
        probes=[('sheep', cmd('/execute if entity @e[tag=w2pkt,limit=1]'))],
        preconditions={'sheep': {'results': [[True, 1]]}},
        witness=['pos']),
    'test_instance_block_action': dict(
        setup=[cmd('/setblock 8 229 8 minecraft:test_instance_block')],
        payload=POS + varint(1) + boolean(False) + varint(1) + varint(1) + varint(1)
        + varint(0) + boolean(False) + varint(0) + boolean(False),
        probes=[('block', cmd('/data get block 8 229 8')),
                ('present', cmd('/execute if block 8 229 8 minecraft:test_instance_block'))],
        preconditions={'present': {'results': [[True, 1]]}},
        witness=[],
        reply={0: None, 4: 'test_instance_block_status'}),
    'use_item_on': dict(
        # The east face of the floor block: the new block lands at the player's level, not inside them.
        setup=[cmd('/setblock 8 229 8 minecraft:stone'), cmd('/setblock 9 229 8 minecraft:air'),
               cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:stone 64'),
               place_player(8.5, 230, 8.5), {'op': 'clear_teleport'}],
        payload=varint(0) + packed_pos(8, 229, 8) + varint(5) + flt(0.5) + flt(0.5) + flt(0.5)
        + boolean(False) + boolean(False) + varint(1),
        probes=[('placed', cmd('/execute if block 9 229 8 minecraft:stone')),
                ('air', cmd('/execute if block 9 229 8 minecraft:air')),
                ('teleport', teleport_state('state'))],
        preconditions={'air': {'results': [[True, 1]]},
                       'teleport': {'state': {'awaiting': False}}},
        witness=['placed']),
    'use_item': dict(
        setup=[cmd('/setblock 8 229 8 minecraft:stone'), cmd('/setblock 8 230 8 minecraft:air'),
               cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:snowball 16'),
               place_player(8.5, 230, 8.5), {'op': 'clear_teleport'},
               packet('player_loaded', b'', record=False)],
        payload=varint(0) + varint(1) + flt(0) + flt(0),
        probes=[('snowball', cmd('/execute if entity @e[type=minecraft:snowball]'))],
        preconditions={'snowball': {'results': [[False, 0]]}},
        witness=['snowball']),
    'custom_click_action': dict(payload=string('minecraft:wave2') + varint(1) + bytes([0])),
}

EXCLUDED = {
    'chat': 'signed player chat needs a live session key; a forged signature disconnects the player',
    'chat_command_signed': 'signed command arguments need the session key and signature chain',
    'chat_session_update': 'updates the profile public key; the payload must be signed by the client key',
    'custom_payload': 'serverbound payloads are codec-registered per channel; an unknown channel is ignored',
    'configuration_acknowledged': 'acknowledging reconfiguration with no request throws "none was requested" (session-ending)',
}

# Handlers a survival player (permission 0, no instabuild) must not run; the permission-0 pass asserts no state change.
PRIVILEGED = {
    'change_difficulty', 'change_game_mode', 'set_game_rule', 'lock_difficulty',
    'set_command_block', 'set_command_minecart', 'set_structure_block',
    'set_jigsaw_block', 'jigsaw_generate', 'set_test_block',
    'test_instance_block_action', 'set_creative_mode_slot',
    'entity_tag_query', 'block_entity_tag_query',
}

# Codec-smoke: decode and dispatch are compared, the handler's effect is not observable
# on this harness, so the case never counts as behavioural parity.
SMOKE = {
    'bundle_item_selected': 'the bundle selection is UI state the item codec does not save or expose',
    'chat_ack': 'clears a pending acknowledgement; no server state witnesses it',
    'chunk_batch_received': 'adjusts the chunk batch rate; no server state witnesses it',
    'client_information': 'updates locale, view distance and skin parts; no server read exposes them',
    'command_suggestion': 'the completion reply is scheduled after the pass, so it is not captured here',
    'container_button_click': 'no button menu is open in this fixture; the click has no state witness',
    'cookie_response': 'unsolicited-cookie rejection runs on the connection thread before the hub',
    'custom_click_action': 'the dialog callback has no server state witness in this fixture',
    'debug_subscription_request': 'changes which debug packets are sent later; nothing here reads it',
    'jigsaw_generate': 'generation needs a template pool no command can declare in this fixture',
    'keep_alive': 'the keep-alive guard runs on the connection thread before the hub',
    'place_recipe': 'the crafted result depends on a recipe display the fixture does not set up',
    'player_loaded': 'marks the client loaded; only a later packet could observe it',
    'pong': 'a keep-alive answer has no vanilla side effect',
    'punch': 'a hand swing is an animation for other clients only',
    'recipe_book_change_settings': 'stores recipe book UI settings; no server state witnesses them',
    'recipe_book_seen_recipe': 'clears a recipe highlight; the next recipe add would show it',
    'resource_pack': 'the required-pack guard runs on the connection thread before the hub',
    'seen_advancements': 'stores the selected advancement tab; no server read exposes it',
    'set_beacon': 'vanilla disconnects unless the payment slot holds a payment item, which no command can fill',
    'spectator_action': 'sets the camera target; no server read exposes the camera',
}

# These guards live on the connection thread; the oracle decodes the body and skips handle().
DECODER_ONLY = {'keep_alive', 'cookie_response', 'resource_pack', 'set_beacon'}

# Vanilla's creative-slot codec throws SkipPacketDecoderException; Sunrise's handler ignores it.
DECODE_SKIP_AT_PERM0 = {'set_creative_mode_slot'}

OBSERVATIONS = {'menu_state', 'craft_menu_state', 'lock_state', 'merchant_state', 'boat_state',
                'player_flags', 'teleport_state', 'movement_state'}

SETUP = [
    # The two worlds default to different difficulties (vanilla Normal, Sunrise Easy); normalise both.
    {'op': 'tick', 'n': 1},
    cmd('/difficulty normal'),
    cmd('/gamerule spawn_mobs false'), cmd('/gamerule advance_time false'),
    cmd('/gamerule advance_weather false'), cmd('/gamerule random_tick_speed 0'),
    cmd('/gamerule keep_inventory false'), cmd('/gamemode creative'),
    cmd('/tick freeze'), cmd('/kill @e[type=!player]'),
    cmd('/fill 6 228 6 10 232 10 minecraft:air'),
    cmd('/fill 6 228 6 10 228 10 minecraft:stone'),
    place_player(8.5, 230, 8.5),
    # Both fixtures start with the client loaded, so hasClientLoaded gates do not depend on case order.
    packet('player_loaded', b'', record=False),
]


def recorded(op):
    kind = op.get('op')
    if kind in ('cmd', 'packet_inject'):
        return op.get('record', True)
    if kind in OBSERVATIONS:
        return True
    return kind == 'tick' and bool(op.get('record'))


def unrecorded(ops):
    return [dict(op, record=False) for op in ops]


def witness_for(name, perm_level):
    witness = CASES[name].get('witness', [])
    if isinstance(witness, dict):
        return witness.get(perm_level, [])
    if name in PRIVILEGED and perm_level == 0:
        return []
    return witness


def reply_for(name, perm_level):
    return CASES[name].get('reply', {}).get(perm_level)


def expected_outcome(name, perm_level):
    if name in DECODER_ONLY:
        return {'java': 'ok', 'sunrise': 'ok', 'java_delivered': 'decoder-only',
                'sunrise_delivered': 'decoder-only', 'kicked': False}
    if perm_level == 0 and name in DECODE_SKIP_AT_PERM0:
        return {'java': 'skipped', 'sunrise': 'ok', 'java_delivered': 'none',
                'sunrise_delivered': 'hub', 'kicked': False}
    return {'java': 'ok', 'sunrise': 'ok', 'java_delivered': 'hub',
            'sunrise_delivered': 'hub', 'kicked': False}


def group(name, perm_level=None):
    case = CASES[name]
    setup = case.get('setup', [])
    prelude = case.get('prelude', [])
    after = case.get('after', [])
    extra = dict(case.get('extra') or {})
    if name in DECODER_ONLY:
        extra['decode_only'] = True
    probes = list(BASE_PROBES)
    if perm_level == 0:
        probes += PERM0_LEAK_PROBES
    probes += case.get('probes', [])
    gamemode = '/gamemode survival' if perm_level == 0 else '/gamemode creative'
    # Reset the connection's menu, pending teleport, difficulty lock and world rules between cases.
    reset = [{'op': 'tick', 'n': 1}, cmd(gamemode), cmd('/difficulty normal'), {'op': 'lock', 'locked': False},
             {'op': 'close_menu'}, {'op': 'tick', 'n': 2}, cmd('/gamerule keep_inventory false'),
             # No entity or block an earlier case left can change this one's probes.
             cmd('/kill @e[type=!player]'),
             cmd('/fill 6 228 6 10 232 10 minecraft:air'),
             cmd('/fill 6 228 6 10 228 10 minecraft:stone'),
             place_player(8.5, 230, 8.5), {'op': 'clear_teleport'}, cmd('/clear @s'),
             # Clear the input, flight and sprint state an earlier case set, so its probes start neutral.
             {'op': 'player_reset'}]
    settle = [{'op': 'tick', 'n': 60}] if name == 'edit_book' else []
    before_ops, after_probes, order = [], [], []
    for entry in probes:
        label, first, *second = entry
        before_ops.append((label, first))
        after_probes.append((label, second[0] if second else first))
    ops = [*unrecorded(reset), *unrecorded(setup), *prelude]
    for label, op in before_ops:
        ops.append(op)
        order.append(('pre', label))
    ops.append(packet(name, case['payload'], extra, perm_level))
    order.append(('inject', None))
    for op in [*after, *settle]:
        ops.append(op)
        if recorded(op):
            order.append(('after', None))
    for label, op in after_probes:
        ops.append(op)
        order.append(('post', label))
    labels = {'pre': [label for label, _ in before_ops], 'post': [label for label, _ in after_probes]}
    # `pre` labels and `post` labels are positional; pair them by label.
    pre_index = {label: i for i, label in enumerate(labels['pre'])}
    post_index = {label: i for i, label in enumerate(labels['post'])}
    LAYOUT[name] = {'order': order, 'pre': pre_index, 'post': post_index}
    return [name, ops]


def run(groups, label, binary):
    work = scratch(label)
    groups_path = work / 'groups.json'
    groups_path.write_text(json.dumps([['global', unrecorded(SETUP)], *groups], ensure_ascii=False),
                           encoding='utf-8')
    started = time.monotonic()
    command = [sys.executable, str(DRIVER), '--groups-file', str(groups_path),
               '--work-dir', str(work / 'run'), '--allow-gaps', '--limit', '1000']
    if binary is not None:
        command[4:4] = ['--binary', str(binary)]
    proc = subprocess.run(command, cwd=str(ROOT), capture_output=True, text=True, timeout=3600)
    elapsed = time.monotonic() - started
    run_dir = work / 'run'
    if proc.returncode:
        raise RuntimeError(
            f'{label}: driver failed ({proc.returncode}) in {work}: '
            f'stdout={proc.stdout[-1200:]} stderr={proc.stderr[-1200:]}')
    vanilla = [json.loads(line) for line in (run_dir / 'vanilla.jsonl').read_text().splitlines()
               if line.strip()]
    rust = [json.loads(line) for line in (run_dir / 'rust.jsonl').read_text().splitlines()
            if line.strip()]
    spans, at = {}, 0
    for cid, ops in groups:
        count = sum(1 for op in ops if recorded(op))
        spans[cid] = (at, at + count)
        at += count
    if len(vanilla) != at or len(rust) != at:
        raise RuntimeError(f'{label}: record count {len(vanilla)}/{len(rust)}, expected {at}')
    per = {}
    for cid, (lo, hi) in spans.items():
        per[cid] = {'java': vanilla[lo:hi], 'sunrise': rust[lo:hi]}
    return {'label': label, 'seconds': round(elapsed, 2), 'records': at, 'cases': per}


def canonical(record):
    return json.dumps(record, sort_keys=True, ensure_ascii=False)


def bisect(names, binary, perm_level=None):
    """Run one group per case after a crash, so a single bad packet is isolated."""
    out = {}
    bad = []
    suffix = f'-perm{perm_level}'
    for name in names:
        try:
            result = run([group(name, perm_level)], f'bisect{suffix}-{name}', binary)
            out[name] = result['cases'][name]
        except Exception as error:  # noqa: BLE001 - reported per case
            out[name] = {'error': str(error)[:800]}
            bad.append(name)
    return out, bad


def normalize_reply(name):
    """ClientboundGameRuleValuesPacket and game_rule_values name the same reply."""
    name = re.sub(r'^Clientbound', '', name)
    name = re.sub(r'Packet$', '', name)
    return re.sub(r'(?<!^)(?=[A-Z])', '_', name).lower()


def comparable(record):
    """One record without the per-engine ingress detail (reply text, delivery channel)."""
    if 'packet' in record:
        packet = dict(record['packet'])
        for key in ('replies', 'delivered', 'left', 'skipped'):
            packet.pop(key, None)
        record = dict(record, packet=packet)
    if record.get('cmd', '').startswith('#menu_state'):
        state = dict(record.get('state', {}))
        state.pop('state_id', None)
        record = dict(record, state=state)
    if record.get('cmd', '').startswith('#merchant_state'):
        state = dict(record.get('state', {}))
        state.pop('window', None)
        record = dict(record, state=state)
    return canonical(record)


def transcript(records):
    return [comparable(record) for record in records]


def contains(record, expected):
    """The expected subrecord: every listed field and nested field matches."""
    if isinstance(expected, dict):
        return isinstance(record, dict) and all(
            key in record and contains(record[key], value) for key, value in expected.items())
    if isinstance(expected, list):
        return (isinstance(record, list) and len(record) == len(expected)
                and all(contains(a, b) for a, b in zip(record, expected)))
    return record == expected


def decode_of(record):
    packet = record.get('packet') or {}
    return packet


def analyse(per, names, perm_level):
    """One row per case with its declared ingress, preconditions and postcondition."""
    rows = []
    for name in names:
        kind = 'codec-smoke' if name in SMOKE else 'behavioural'
        row = {'name': name, 'id': PACKETS.index(name), 'kind': kind,
               'expected': expected_outcome(name, perm_level)}
        java = per[name].get('java')
        sun = per[name].get('sunrise')
        if java is None or sun is None:
            row['cross_engine'] = False
            row['error'] = per[name].get('error', 'missing records')
            rows.append(row)
            continue
        marker = f'#packet_inject {name}'
        jidx = [i for i, r in enumerate(java) if r.get('cmd') == marker]
        sidx = [i for i, r in enumerate(sun) if r.get('cmd') == marker]
        row['marker'] = len(jidx) == 1 and len(sidx) == 1
        jidx = jidx[0] if len(jidx) == 1 else None
        sidx = sidx[0] if len(sidx) == 1 else None
        if jidx is None or sidx is None:
            row['cross_engine'] = False
            rows.append(row)
            continue
        jpacket = decode_of(java[jidx])
        spacket = decode_of(sun[sidx])
        expected = row['expected']
        row['java_decode'] = jpacket.get('decode')
        row['sunrise_decode'] = spacket.get('decode')
        row['java_delivered'] = jpacket.get('delivered') or (
            'none' if row['java_decode'] == 'skipped' else 'hub')
        row['sunrise_delivered'] = spacket.get('delivered') or (
            'none' if row['sunrise_decode'] == 'skipped' else 'hub')
        row['java_kicked'] = bool(jpacket.get('kicked'))
        row['sunrise_kicked'] = bool(spacket.get('kicked'))
        row['outcome_ok'] = (
            row['java_decode'] == expected['java'] and row['sunrise_decode'] == expected['sunrise']
            and row['java_delivered'] == expected['java_delivered']
            and row['sunrise_delivered'] == expected['sunrise_delivered']
            and row['java_kicked'] == expected['kicked']
            and row['sunrise_kicked'] == expected['kicked'])
        order = LAYOUT[name]['order']
        row['records'] = len(order) == len(java) == len(sun)
        pre_labels, post_labels = LAYOUT[name]['pre'], LAYOUT[name]['post']
        pre = {'java': {}, 'sunrise': {}}
        post = {'java': {}, 'sunrise': {}}
        if row['records']:
            for engine, records in (('java', java), ('sunrise', sun)):
                seen_pre = seen_post = 0
                for (phase, label), record in zip(order, records):
                    if phase == 'pre':
                        pre[engine][label] = record
                        seen_pre += 1
                    elif phase == 'post':
                        post[engine][label] = record
                        seen_post += 1
                row[f'{engine}_pre_count'] = seen_pre == len(pre_labels)
                row[f'{engine}_post_count'] = seen_post == len(post_labels)
        row['preconditions'] = row['records'] and all(
            exists(pre[e], label, expected_value)
            for label, expected_value in CASES[name].get('preconditions', {}).items()
            for e in ('java', 'sunrise'))
        expected_post = CASES[name].get('post', {}).get(perm_level, {})
        row['post'] = row['records'] and all(
            exists(post[e], label, expected_value)
            for label, expected_value in expected_post.items()
            for e in ('java', 'sunrise'))
        changed = {'java': [], 'sunrise': []}
        for engine in changed:
            for label in pre_labels:
                if label in post_labels and comparable(pre[engine][label]) != comparable(post[engine][label]):
                    changed[engine].append(label)
        row['changed'] = changed
        witness = witness_for(name, perm_level)
        row['witness'] = witness
        row['witness_ok'] = all(
            label in changed['java'] and label in changed['sunrise'] for label in witness)
        row['refusal_ok'] = bool(witness) or (
            not changed['java'] and not changed['sunrise'])
        expected_reply = reply_for(name, perm_level)
        if expected_reply is not None or (name in CASES and 'reply' in CASES[name]):
            java_replies = [normalize_reply(r) for r in jpacket.get('replies', [])]
            sunrise_replies = spacket.get('replies', [])
            row['java_replies'] = java_replies
            row['sunrise_replies'] = sunrise_replies
            if expected_reply is None:
                row['reply_ok'] = (expected_reply not in java_replies
                                   and expected_reply not in sunrise_replies
                                   and 'disconnect' not in java_replies
                                   and 'disconnect' not in sunrise_replies)
            else:
                row['reply_ok'] = (expected_reply in java_replies
                                   and expected_reply in sunrise_replies)
        else:
            row['reply_ok'] = True
        if perm_level == 0 and name in DECODE_SKIP_AT_PERM0:
            # The engines' marker records differ on purpose (skip vs delivered); the rest must match.
            same = (transcript(java[:jidx]) == transcript(sun[:sidx])
                    and transcript(java[jidx + 1:]) == transcript(sun[sidx + 1:]))
        else:
            same = transcript(java) == transcript(sun)
        row['cross_engine'] = (row['marker'] and row['outcome_ok'] and row['records']
                               and row['preconditions'] and row['post'] and row['reply_ok']
                               and same and row['witness_ok'] and row['refusal_ok'])
        if not row['cross_engine']:
            row['java'] = java
            row['sunrise'] = sun
        rows.append(row)
    return rows


def exists(records, label, expected):
    return label in records and contains(records[label], expected)


def neutrality(binary, perm_level=0):
    """Alone == Batched == Shuffled for the permission-0 privileged sample."""
    sample = [n for n in sorted(PRIVILEGED) if n in CASES and n not in SMOKE]
    modes = {'alone': {}, 'batched': {}, 'shuffled': {}}
    for name in sample:
        result = run([group(name, perm_level)], f'neutral-alone-{name}', binary)
        modes['alone'][name] = result['cases'][name]
    batched = run([group(n, perm_level) for n in sample], 'neutral-batched', binary)
    modes['batched'] = batched['cases']
    order = list(sample)
    random.Random(0).shuffle(order)
    shuffled = run([group(n, perm_level) for n in order], 'neutral-shuffled', binary)
    modes['shuffled'] = shuffled['cases']
    rows = []
    identical = True
    for name in sample:
        per_mode = {mode: {engine: [canonical(r) for r in modes[mode][name][engine]]
                           for engine in ('java', 'sunrise')}
                    for mode in modes}
        same = all(len({tuple(per_mode[m][e]) for m in modes}) == 1
                   for e in ('java', 'sunrise'))
        identical = identical and same
        rows.append({'name': name, 'same': same, 'modes': per_mode})
    return {'perm_level': perm_level, 'sample': sample,
            'shuffled_order': order, 'identical': identical, 'rows': rows}


def run_matrix(names, binary, perm_level):
    """Run every selected case at one permission level and write its report."""
    suffix = f'-perm{perm_level}'
    started = time.monotonic()
    per = None
    isolated = []
    batch_failed = False
    # Movement, the teleport ack and the anvil rename run alone, after their own clean setup.
    # The spectator teleport also moves the live client's flight state, so it gets its own run.
    movement = [n for n in names
                if n.startswith('move_')
                or n in ('accept_teleportation', 'player_abilities', 'rename_item',
                         'teleport_to_entity')]
    batched_names = [n for n in names if n not in movement]
    try:
        result = run([group(n, perm_level) for n in batched_names], f'batched{suffix}', binary)
        per = result['cases']
        seconds = result['seconds']
        for name in movement:
            solo = run([group(name, perm_level)], f'isolated{suffix}-{name}', binary)
            per[name] = solo['cases'][name]
            seconds += solo['seconds']
    except Exception as error:  # noqa: BLE001 - bisected below
        print('batched run failed, isolating per packet:', str(error)[:400])
        # Solo retries are diagnostic only: a failed batch still fails the run.
        per, isolated = bisect(names, binary, perm_level)
        batch_failed = True
        seconds = round(time.monotonic() - started, 2)

    rows = analyse(per, names, perm_level)
    behavioural = [r for r in rows if r['kind'] == 'behavioural']
    smoke = [r for r in rows if r['kind'] == 'codec-smoke']
    new_diffs = [r['name'] for r in behavioural if not r.get('cross_engine')]
    smoke_diffs = [r['name'] for r in smoke if not r.get('cross_engine')]
    privileged = [r for r in behavioural if r['name'] in PRIVILEGED]
    if perm_level == 0:
        applied = []
        refused = [r['name'] for r in privileged if r.get('cross_engine')
                   and not r['changed']['java'] and not r['changed']['sunrise']]
    else:
        applied = [r['name'] for r in privileged if r.get('cross_engine')]
        refused = []
    binary_path = binary or default_binary()
    try:
        from tools import test_rust_parity as base
        lock, jars, _libraries = base.verify_artifacts()
        provenance = {
            'minecraft': lock['minecraft']['version'],
            'server_jar_sha256': lab.digest(jars['server'], 'sha256'),
            'binary': str(binary_path),
            'binary_sha256': lab.digest(binary_path, 'sha256') if binary_path.exists() else None,
        }
    except Exception as error:  # noqa: BLE001 - provenance is reported, not a hidden pass
        provenance = {'error': str(error)[:400]}
    report = {
        'domain': 'packets', 'perm_level': perm_level, 'head': head(),
        'inventory': len(PACKETS), 'injected': len(names),
        'excluded': EXCLUDED,
        'behavioural': [n for n in names if n not in SMOKE],
        'codec_smoke': {n: SMOKE[n] for n in names if n in SMOKE},
        'seconds': seconds,
        'provenance': provenance,
        'decode_ok': {'java': sum(1 for r in rows if r.get('java_decode') == 'ok'),
                      'sunrise': sum(1 for r in rows if r.get('sunrise_decode') == 'ok')},
        'behavioural_ok': sum(1 for r in behavioural if r.get('cross_engine')),
        'smoke_ok': sum(1 for r in smoke if r.get('cross_engine')),
        'new_diffs': new_diffs, 'smoke_diffs': smoke_diffs, 'isolated': isolated,
        'batch_failed': batch_failed,
        'witness_failures': sorted(r['name'] for r in behavioural
                                   if not r.get('witness_ok') or not r.get('refusal_ok')),
        'rows': rows,
    }
    report['privileged'] = sorted(PRIVILEGED)
    report['privileged_applied'] = applied
    report['privileged_refused'] = refused
    report_path = scratch(f'report-perm{perm_level}') / f'packet-report-perm{perm_level}.json'
    report_path.write_text(json.dumps(report, indent=2) + '\n', encoding='utf-8')
    print(json.dumps({k: report[k] for k in ('perm_level', 'head', 'inventory', 'injected',
                                             'seconds', 'decode_ok', 'behavioural_ok',
                                             'smoke_ok', 'new_diffs', 'smoke_diffs',
                                             'isolated', 'batch_failed',
                                             'witness_failures')}, indent=2))
    print(json.dumps({k: report[k] for k in ('privileged_applied', 'privileged_refused')},
                     indent=2))
    for row in rows:
        if not row.get('cross_engine'):
            print('DIFF', row['name'], json.dumps(row, ensure_ascii=False)[:900])
    ok = not (new_diffs or smoke_diffs or isolated or batch_failed or report['witness_failures'])
    return ok, report_path


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path,
                        help='built sunrise-client; the driver builds the vanilla profile when omitted')
    parser.add_argument('--only')
    parser.add_argument('--perm-level', type=int, choices=(0, 4), default=None,
                        help='4: op + instabuild; 0: survival, no instabuild; default: both')
    parser.add_argument('--neutrality', action='store_true',
                        help='run the permission-0 sample Alone, Batched and Shuffled')
    parser.add_argument('--keep', action='store_true')
    parser.add_argument('--list', action='store_true')
    args = parser.parse_args(argv)
    if args.list:
        behavioural = [n for n in PACKETS if n in CASES and n not in SMOKE]
        print(f'{len(PACKETS)} inbound play packets; {len(CASES)} injected '
              f'({len(behavioural)} behavioural, {len(SMOKE)} codec-smoke); {len(EXCLUDED)} excluded')
        for name in PACKETS:
            print(f'{PACKETS.index(name):2d} {name:32s}',
                  'privileged' if name in PRIVILEGED else '',
                  'codec-smoke' if name in SMOKE else '',
                  'excluded' if name in EXCLUDED else 'injected' if name in CASES else 'MISSING')
        return 0
    RUN.mkdir(parents=True, exist_ok=True)
    missing = [n for n in PACKETS if n not in CASES and n not in EXCLUDED]
    if missing:
        sys.exit(f'no case or exclusion for: {missing}')
    names = [n for n in PACKETS if n in CASES]
    if args.only is not None:
        wanted = {name.strip() for name in args.only.split(',') if name.strip()}
        if not wanted:
            sys.exit('--only selected no packets')
        unknown = sorted(wanted - set(names))
        if unknown:
            sys.exit(f'--only names not injected: {unknown}')
        names = [n for n in names if n in wanted]
    binary = args.binary.resolve() if args.binary else None

    if args.neutrality:
        started = time.monotonic()
        result = neutrality(binary)
        result['seconds'] = round(time.monotonic() - started, 2)
        report_dir = scratch('neutrality')
        (report_dir / 'neutrality-perm0.json').write_text(
            json.dumps(result, indent=2) + '\n', encoding='utf-8')
        print(json.dumps({'sample': result['sample'], 'identical': result['identical'],
                          'shuffled_order': result['shuffled_order'],
                          'seconds': result['seconds']}, indent=2))
        for row in result['rows']:
            if not row['same']:
                print('DIFF', row['name'], json.dumps(row, ensure_ascii=False)[:1200])
        if result['identical'] and not args.keep:
            for path in SCRATCH:
                if path != report_dir:
                    shutil.rmtree(path, ignore_errors=True)
        return 0 if result['identical'] else 1

    levels = [args.perm_level] if args.perm_level is not None else [4, 0]
    results = [run_matrix(names, binary, level) for level in levels]
    ok = all(result[0] for result in results)
    if ok and not args.keep:
        for path in SCRATCH:
            if not path.name.startswith('report-') and not path.name.startswith('neutrality-'):
                shutil.rmtree(path, ignore_errors=True)
    else:
        print('diagnostics kept in:', [str(path) for path in SCRATCH])
    return 0 if ok else 1


if __name__ == '__main__':
    sys.exit(main())
