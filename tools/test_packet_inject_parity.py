#!/usr/bin/env python3
"""Domain 2 (scaled): inject every inbound play packet into a live session and compare the exact command probes."""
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


def container_click(slot, button=0, mode=0, window='open', state='current'):
    payload = (varint(0) + varint(0) + struct.pack('>h', slot) + bytes([button])
               + varint(mode) + varint(0) + boolean(False))
    extra = {}
    if window:
        extra['window'] = window
    if state:
        extra['state_id'] = state
    return packet('container_click', payload, extra, record=False)


def tick_end():
    return packet('client_tick_end', b'', record=False)


POS = packed_pos(8, 229, 8)
AIR = 'minecraft:air'
# Fixed UUIDs keep the summoned target's network id resolvable on both engines.
ZOMBIE_UUID = [1, 2, 3, 4]
MINECART_UUID = [1, 2, 3, 5]
INTERACT_UUID = [1, 2, 3, 6]
BOAT_UUID = [1, 2, 3, 7]
VILLAGER_UUID = [1, 2, 3, 8]

# Common probes: the player's position and held item are cheap and expose most movement and hand packets.
BASE_PROBES = [cmd('/data get entity @s Pos'), cmd('/data get entity @s SelectedItem.id')]


def probes(*extra):
    return [*BASE_PROBES, *extra]


# name -> (setup commands, payload, extra probes).  Missing names are excluded.
CASES = {
    'accept_teleportation': (
        [],
        varint(0) + double(9.5) + double(230) + double(8.5) + flt(0) + flt(0),
        probes(), {'teleport_id': 'pending'}),
    'attack': (
        [cmd('/kill @e[type=!player]'),
         cmd('/summon minecraft:zombie 9.5 230 8.5 {Tags:["w2pkt"],UUID:[I;1,2,3,4],NoAI:1b,NoGravity:1b,Invulnerable:0b,PersistenceRequired:1b,Health:20f}'),
         {'op': 'tick', 'n': 1}, cmd('/tp @s 8.5 230 8.5 0 0')],
        b'', probes(cmd('/execute if entity @e[tag=w2pkt,limit=1,nbt={Health:20f}]')),
        {'entity_uuid': ZOMBIE_UUID}),
    'block_entity_tag_query': (
        [cmd('/setblock 8 229 8 minecraft:chest{Items:[{Slot:0b,id:"minecraft:diamond",count:2}]}')],
        varint(1) + POS, probes(cmd('/data get block 8 229 8 Items'))),
    'bundle_item_selected': (
        [cmd('/clear @s')],
        varint(0) + varint(-1), probes()),
    'change_difficulty': (
        [cmd('/difficulty easy')],
        varint(2), probes(cmd('/difficulty'))),
    'change_game_mode': (
        [cmd('/gamemode creative')],
        varint(0), probes(cmd('/execute if entity @s[gamemode=survival]'))),
    'chat_ack': (
        [], varint(0), probes()),
    'chat_command': (
        [cmd('/setblock 8 229 8 minecraft:air')],
        string('setblock 8 229 8 minecraft:gold_block'),
        probes(cmd('/execute if block 8 229 8 minecraft:gold_block'))),
    'chunk_batch_received': (
        [], flt(1.0), probes()),
    'client_command': (
        [], varint(2), probes()),
    'client_tick_end': (
        [], b'', probes()),
    'client_information': (
        [], string('en_us') + bytes([8]) + varint(0) + boolean(True) + bytes([0x7F])
        + varint(1) + boolean(False) + boolean(True) + varint(0), probes()),
    'command_suggestion': (
        [cmd('/setblock 8 229 8 minecraft:air')],
        varint(4) + string('/setblock 8 229 8 minecraft:gold_block'),
        probes(cmd('/execute if block 8 229 8 minecraft:gold_block'))),
    'container_button_click': (
        [], varint(0) + varint(0), probes(cmd('/data get entity @s Inventory'))),
    'container_click': (
        [cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:stone 3')],
        varint(0) + varint(0) + struct.pack('>h', 36) + bytes([0]) + varint(1)
        + varint(0) + boolean(False), probes(cmd('/data get entity @s Inventory')),
        {'state_id': 'current'}),
    'container_close': (
        [cmd('/setblock 8 229 8 minecraft:chest'), use_block(8, 229, 8)],
        varint(0), probes(menu_state('after')), {'window': 'open'}, [menu_state('before')]),
    'container_slot_state_changed': (
        [cmd('/setblock 8 229 8 minecraft:crafter'), use_block(8, 229, 8), {'op': 'tick', 'n': 1}],
        varint(0) + varint(0) + boolean(False),
        probes(cmd('/data get block 8 229 8 disabled_slots')),
        {'window': 'open', 'window_index': 1}),
    'cookie_response': (
        [], string('minecraft:wave2') + boolean(False), probes()),
    'debug_subscription_request': (
        [], varint(0), probes()),
    'edit_book': (
        [cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:writable_book 1')],
        varint(0) + varint(1) + string('wave2 page') + boolean(False),
        probes(cmd('/data get entity @s SelectedItem.components'))),
    'entity_tag_query': (
        [cmd('/summon minecraft:zombie 9.5 230 8.5 {Tags:["w2pkt"],UUID:[I;1,2,3,4],NoAI:1b,NoGravity:1b,PersistenceRequired:1b}')],
        varint(1) + varint(0), probes(cmd('/data get entity @e[tag=w2pkt,limit=1] Health')),
        {'entity_uuid': ZOMBIE_UUID, 'target_id_varint': 1}),
    'interact': (
        [cmd('/kill @e[type=!player]'),
         cmd('/summon minecraft:sheep 9.5 230 8.5 {Tags:["w2pkt"],UUID:[I;1,2,3,6],NoAI:1b,NoGravity:1b,PersistenceRequired:1b,Sheared:0b}'),
         {'op': 'tick', 'n': 1}, cmd('/clear @s'), cmd('/item replace entity @s weapon.mainhand with minecraft:shears 1'),
         cmd('/tp @s 8.5 230 8.5 0 0')],
        bytes([0, 0]) + boolean(False),
        probes(cmd('/data get entity @e[tag=w2pkt,limit=1] Sheared')), {'entity_uuid': INTERACT_UUID}),
    'jigsaw_generate': (
        [cmd('/setblock 8 229 8 minecraft:jigsaw')],
        POS + varint(1) + boolean(False), probes(cmd('/data get block 8 229 8'))),
    'keep_alive': (
        [], struct.pack('>q', 1), probes()),
    'lock_difficulty': (
        [cmd('/difficulty normal')],
        boolean(True), probes(lock_state(), cmd('/difficulty')), None, [lock_state()]),
    'move_player_pos': (
        [place_player(8.5, 229, 8.5), {'op': 'clear_teleport'},
         {'op': 'tick', 'n': 1}, tick_end()],
        double(9.5) + double(229) + double(8.5) + bytes([1]), probes()),
    'move_player_pos_rot': (
        [place_player(8.5, 229, 8.5), {'op': 'clear_teleport'},
         {'op': 'tick', 'n': 1}, tick_end()],
        double(9.5) + double(229) + double(8.5) + flt(90) + flt(10) + bytes([1]),
        probes(cmd('/data get entity @s Rotation'))),
    'move_player_rot': (
        [place_player(8.5, 229, 8.5), {'op': 'clear_teleport'},
         {'op': 'tick', 'n': 1}, tick_end()],
        flt(90) + flt(10) + bytes([1]), probes(cmd('/data get entity @s Rotation'))),
    'move_player_status_only': (
        [place_player(8.5, 229, 8.5), {'op': 'clear_teleport'},
         {'op': 'tick', 'n': 1}, tick_end()],
        bytes([1]), probes()),
    'move_vehicle': (
        [cmd('/kill @e[type=!player]'),
         cmd('/summon minecraft:oak_boat 9.5 229 8.5 {Tags:["w2pkt"],UUID:[I;1,2,3,7],NoGravity:1b}'),
         {'op': 'tick', 'n': 1}, packet('player_loaded', b'', record=False),
         use_entity(BOAT_UUID), {'op': 'clear_teleport'}, {'op': 'tick', 'n': 3}],
        double(10.5) + double(229) + double(8.5) + flt(0) + flt(0) + boolean(True),
        probes(cmd('/data get entity @e[tag=w2pkt,limit=1] Pos'), boat_state('after'))),
    'paddle_boat': (
        [cmd('/kill @e[type=!player]'),
         cmd('/summon minecraft:oak_boat 9.5 229 8.5 {Tags:["w2pkt"],UUID:[I;1,2,3,7],NoGravity:1b}'),
         {'op': 'tick', 'n': 1}, packet('player_loaded', b'', record=False),
         use_entity(BOAT_UUID), {'op': 'clear_teleport'}, {'op': 'tick', 'n': 3}],
        boolean(True) + boolean(False), probes(boat_state('after')),
        {'after': [{'op': 'tick', 'n': 1}]}),
    'pick_item_from_block': (
        [cmd('/clear @s'), cmd('/setblock 8 229 8 minecraft:stone'), cmd('/tp @s 8.5 230 8.5 0 0')],
        POS + boolean(False), probes(cmd('/data get entity @s SelectedItem.id'))),
    'pick_item_from_entity': (
        [cmd('/kill @e[type=!player]'),
         cmd('/summon minecraft:zombie 9.5 230 8.5 {Tags:["w2pkt"],UUID:[I;1,2,3,4],NoAI:1b,NoGravity:1b,PersistenceRequired:1b}'),
         {'op': 'tick', 'n': 1}, cmd('/clear @s')],
        boolean(False), probes(cmd('/data get entity @s SelectedItem.id')), {'entity_uuid': ZOMBIE_UUID}),
    'ping_request': (
        [], struct.pack('>q', 1), probes()),
    'place_recipe': (
        [cmd('/clear @s')],
        varint(0) + varint(0) + boolean(False), probes(cmd('/data get entity @s Inventory'))),
    'player_abilities': (
        [], bytes([2]), probes(cmd('/data get entity @s abilities'))),
    'player_action': (
        [cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:stone 5'),
         cmd('/tp @s 8.5 230 8.5 0 0')],
        varint(4) + POS + bytes([0]) + varint(1),
        probes(cmd('/data get entity @s SelectedItem.count'))),
    'player_command': (
        [cmd('/tp @s 8.5 230 8.5 0 0'), cmd('/clear @s')],
        varint(1) + varint(1) + varint(0),
        probes(cmd('/attribute @s minecraft:movement_speed get'))),
    'player_input': (
        [cmd('/tp @s 8.5 230 8.5 0 0'), cmd('/clear @s')],
        bytes([0x41]), probes()),
    'player_loaded': (
        [], b'', probes()),
    'pong': (
        [], struct.pack('>i', 1), probes()),
    'punch': (
        [cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:diamond_sword 1'),
         cmd('/item replace entity @s weapon.mainhand with minecraft:diamond_sword 1')],
        b'', probes()),
    'recipe_book_change_settings': (
        [], varint(0) + boolean(True) + boolean(False), probes()),
    'recipe_book_seen_recipe': (
        [], varint(0), probes()),
    'rename_item': (
        [cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:stone 1'),
         cmd('/setblock 8 229 8 minecraft:anvil'), cmd('/xp add @s 5 levels'),
         use_block(8, 229, 8), container_click(30), container_click(0)],
        string('wave2'), probes(menu_state('after'), cmd('/data get entity @s Inventory')),
        {'after': [{'op': 'tick', 'n': 1}, container_click(2), {'op': 'tick', 'n': 1},
                   container_click(30), {'op': 'tick', 'n': 1}]}),
    'resource_pack': (
        [], bytes(16) + varint(7), probes()),
    'seen_advancements': (
        [], varint(1), probes()),
    'select_trade': (
        [cmd('/kill @e[type=!player]'),
         cmd('/summon minecraft:villager 9.5 230 8.5 {Tags:["w2pkt"],UUID:[I;1,2,3,8],NoAI:1b,NoGravity:1b,PersistenceRequired:1b,VillagerData:{profession:"minecraft:librarian",level:2,type:"minecraft:plains"},Offers:{Recipes:[{buy:{id:"minecraft:paper",count:1},sell:{id:"minecraft:emerald",count:1},maxUses:12,xp:1}]}}'),
         {'op': 'tick', 'n': 3}, cmd('/item replace entity @s hotbar.0 with minecraft:paper 16'),
         packet('player_loaded', b'', record=False), use_entity(VILLAGER_UUID),
         {'op': 'tick', 'n': 3}],
        varint(0), probes(merchant_state('after'))),
    'set_beacon': (
        [cmd('/setblock 8 229 8 minecraft:beacon'), use_block(8, 229, 8)],
        boolean(False) + boolean(False), probes(menu_state('after')), None, [menu_state('before')]),
    'set_carried_item': (
        [cmd('/clear @s'), cmd('/item replace entity @s hotbar.3 with minecraft:emerald 5')],
        struct.pack('>h', 3), probes(cmd('/data get entity @s SelectedItem.count'))),
    'set_command_block': (
        [cmd('/setblock 8 229 8 minecraft:command_block{Command:"say before"}')],
        POS + string('say wave2') + varint(0) + bytes([0]),
        probes(cmd('/data get block 8 229 8 Command'))),
    'set_command_minecart': (
        [cmd('/kill @e[type=!player]'),
         cmd('/summon minecraft:command_block_minecart 9.5 230 8.5 {Tags:["w2pkt"],UUID:[I;1,2,3,5],Command:"say before"}'),
         {'op': 'tick', 'n': 1}],
        string('say wave2') + boolean(True),
        probes(cmd('/data get entity @e[tag=w2pkt,limit=1] Command')), {'entity_uuid': MINECART_UUID}),
    'set_creative_mode_slot': (
        [cmd('/item replace entity @s hotbar.0 with minecraft:stone 3')],
        struct.pack('>h', 36) + boolean(False),
        probes(cmd('/data get entity @s Inventory'))),
    'set_game_rule': (
        [cmd('/gamerule keep_inventory false')],
        varint(1) + string('minecraft:keep_inventory') + string('true'),
        probes(cmd('/gamerule keep_inventory'))),
    'set_jigsaw_block': (
        [cmd('/setblock 8 229 8 minecraft:jigsaw')],
        POS + string('minecraft:wave2') + string('minecraft:wave2') + string('minecraft:empty')
        + string('minecraft:stone') + string('aligned') + varint(0) + varint(0),
        probes(cmd('/data get block 8 229 8 name'))),
    'set_structure_block': (
        [cmd('/setblock 8 229 8 minecraft:structure_block{mode:"DATA"}')],
        POS + varint(0) + varint(0) + string('minecraft:wave2') + bytes([0, 0, 0])
        + bytes([1, 1, 1]) + varint(0) + varint(0) + string('') + flt(1.0)
        + varint(0) + bytes([0]),
        probes(cmd('/data get block 8 229 8 name'))),
    'set_test_block': (
        [cmd('/setblock 8 229 8 minecraft:test_block')],
        POS + varint(0) + string('wave2'), probes(cmd('/data get block 8 229 8 message'))),
    'sign_update': (
        [cmd('/setblock 8 229 8 minecraft:oak_sign'), use_block(8, 229, 8)],
        POS + string('wave2') + string('line two') + string('') + string('') + boolean(True),
        probes(cmd('/data get block 8 229 8 front_text'))),
    'spectator_action': (
        [], varint(0), probes()),
    'teleport_to_entity': (
        [], bytes(16), probes()),
    'test_instance_block_action': (
        [cmd('/setblock 8 229 8 minecraft:test_instance_block')],
        POS + varint(1) + boolean(False) + varint(1) + varint(1) + varint(1)
        + varint(0) + boolean(False) + varint(0) + boolean(False),
        probes(cmd('/data get block 8 229 8'))),
    'use_item_on': (
        [cmd('/setblock 8 229 8 minecraft:stone'), cmd('/setblock 8 230 8 minecraft:air'),
         cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:stone 64'),
         cmd('/tp @s 8.5 230 8.5 0 0')],
        varint(0) + POS + varint(1) + flt(0.5) + flt(1.0) + flt(0.5)
        + boolean(False) + boolean(False) + varint(1),
        probes(cmd('/execute if block 8 230 8 minecraft:stone'),
               cmd('/clear @s minecraft:stone 0'))),
    'use_item': (
        [cmd('/setblock 8 229 8 minecraft:stone'), cmd('/setblock 8 230 8 minecraft:air'),
         cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:stone 64'),
         cmd('/tp @s 8.5 230 8.5 0 0')],
        varint(0) + varint(1) + flt(0) + flt(0),
        probes(cmd('/execute if block 8 230 8 minecraft:stone'),
               cmd('/clear @s minecraft:stone 0'))),
    'custom_click_action': (
        [], string('minecraft:wave2') + varint(1) + bytes([0]), probes()),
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

# A tag query's whole effect is its out-of-band reply, so its state probes prove no side effect, not a refusal.
REPLY_ONLY = {'entity_tag_query', 'block_entity_tag_query'}

# Probes added to every permission-0 case, so the pass also covers state outside the packet's own.
PERM0_EXTRA_PROBES = [
    cmd('/execute if entity @s[gamemode=survival]'),
    cmd('/execute if entity @s[gamemode=creative]'),
    cmd('/difficulty'),
    cmd('/gamerule keep_inventory'),
    cmd('/data get entity @s SelectedItem.id'),
]

# Privileged packets are what a batch could leak across cases, so the sample is all of them.
NEUTRALITY_SAMPLE = [
    'change_difficulty', 'change_game_mode', 'set_command_block',
    'set_command_minecart', 'set_structure_block', 'set_jigsaw_block',
    'set_test_block', 'set_creative_mode_slot',
]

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
]


def unrecorded(ops):
    return [dict(op, record=False) if op.get('op') == 'cmd' else op for op in ops]


def group(name, perm_level=None):
    setup, payload, case_probes, *rest = CASES[name]
    extra = rest[0] if rest and isinstance(rest[0], dict) else ({'owner_id_prefix': True} if rest and rest[0] else None)
    extra = dict(extra or {})
    after = extra.pop('after', [])
    if name in CONNECTION_ONLY or name == 'set_beacon':
        extra['decode_only'] = True
    gamemode = '/gamemode survival' if perm_level == 0 else '/gamemode creative'
    # Reset the connection's menu, pending teleport, difficulty lock and world rules between cases.
    reset = [{'op': 'tick', 'n': 1}, cmd(gamemode), cmd('/difficulty normal'), {'op': 'lock', 'locked': False},
             {'op': 'close_menu'}, {'op': 'tick', 'n': 2}, cmd('/gamerule keep_inventory false'),
             place_player(8.5, 230, 8.5), cmd('/clear @s')]
    settle = [{'op': 'tick', 'n': 60}] if name == 'edit_book' else []
    post = [*case_probes, *PERM0_EXTRA_PROBES] if perm_level is not None else case_probes
    # The same probes run before and after, so a state change is the difference of identical lists.
    pre = [dict(op, record=True) for op in post]
    if name == 'accept_teleportation':
        # The live client acks a teleport by itself; make the challenge the last op before the injection.
        pre.append(teleport_challenge(9.5, 230, 8.5))
    boundary = [tick_end()] if name.startswith('move_') else []
    return [name, [*unrecorded(reset), *unrecorded(setup), *pre, *boundary,
                   packet(name, payload, extra, perm_level), *after, *settle, *post]]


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
        count = sum(1 for op in ops if (
            (op.get('op') == 'packet_inject' and op.get('record', True))
            or (op.get('op') == 'cmd' and op.get('record', True))
            or op.get('op') in ('menu_state', 'craft_menu_state', 'lock_state',
                                'merchant_state', 'boat_state')
            or (op.get('op') == 'tick' and op.get('record'))))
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


# Connection-thread and reply-only cases are decoder smoke tests, never behavioural parity.
DECODER_ONLY = {
    'keep_alive': 'the keep-alive guard runs on the connection thread before the hub',
    'cookie_response': 'unsolicited-cookie rejection runs on the connection thread',
    'resource_pack': 'required-pack refusal runs on the connection thread',
    'ping_request': 'the pong reply is out of band and not captured on Sunrise',
    'command_suggestion': 'the suggestion reply is out of band and not captured on Sunrise',
    'entity_tag_query': 'the tag-query reply is out of band and not captured on Sunrise',
    'block_entity_tag_query': 'the tag-query reply is out of band and not captured on Sunrise',
    'set_beacon': 'vanilla disconnects unless the payment slot holds a payment item, which no command can fill',
    'client_command': 'its only reply is the game-rule values, which the Sunrise harness does not capture',
}

# Reply-only packets: Java's outbound reply is the witness that the handler ran.
REPLY_WITNESS = {'client_command', 'entity_tag_query', 'block_entity_tag_query'}

# Packets whose permission-4 pass must change a probe, so a matching no-op cannot pass.
POSITIVE_WITNESS = {
    'chat_command', 'move_vehicle', 'paddle_boat', 'player_command', 'player_abilities',
    'sign_update', 'select_trade', 'container_slot_state_changed',
}

# These guards live on the connection thread; the oracle decodes the body and skips handle().
CONNECTION_ONLY = {'keep_alive', 'cookie_response', 'resource_pack'}

# Vanilla's creative-slot codec throws SkipPacketDecoderException; Sunrise's handler ignores it.
DECODE_SKIP_AT_PERM0 = {'set_creative_mode_slot'}

# Privileged packets whose handler effect has no state witness in this fixture.
NO_WITNESS = {'jigsaw_generate', 'test_instance_block_action'}


def comparable(records):
    """Records without the per-engine ingress detail (reply text, delivery channel)."""
    out = []
    for record in records:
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
        out.append(record)
    return [canonical(r) for r in out]


def analyse(per, names, perm_level):
    """One row per case; permission-0 rows also say whether the state moved."""
    rows = []
    for name in names:
        row = {'name': name, 'id': PACKETS.index(name), 'decoder_only': name in DECODER_ONLY}
        java = per[name].get('java')
        sun = per[name].get('sunrise')
        if java is None or sun is None:
            row['cross_engine'] = False
            row['error'] = per[name].get('error', 'missing records')
            rows.append(row)
            continue
        marker = f'#packet_inject {name}'

        def at(records):
            return next((i for i, r in enumerate(records) if r.get('cmd') == marker), None)

        jidx, sidx = at(java), at(sun)
        jpacket = java[jidx].get('packet', {}) if jidx is not None else {}
        spacket = sun[sidx].get('packet', {}) if sidx is not None else {}
        row['java_decode'] = jpacket.get('decode')
        row['sunrise_decode'] = spacket.get('decode')
        row['java_kicked'] = bool(jpacket.get('kicked'))
        row['sunrise_kicked'] = bool(spacket.get('kicked'))
        row['java_replies'] = jpacket.get('replies', [])
        row['privileged'] = name in PRIVILEGED
        row['state_observable'] = name not in REPLY_ONLY
        row['witness'] = name not in NO_WITNESS
        row['java_no_side_effect'] = (
            jidx is not None and comparable(java[:jidx]) == comparable(java[jidx + 1:]))
        row['sunrise_no_side_effect'] = (
            sidx is not None and comparable(sun[:sidx]) == comparable(sun[sidx + 1:]))
        row['no_state_change'] = bool(row['java_no_side_effect']
                                      and row['sunrise_no_side_effect'])
        row['witness_ok'] = name not in POSITIVE_WITNESS or (
            not row['java_no_side_effect'] and not row['sunrise_no_side_effect'])
        if row['decoder_only']:
            # A decoder case has to decode; its reply/kick is reported, not compared.
            expected_skip = perm_level == 0 and name in DECODE_SKIP_AT_PERM0
            decoded = ((row['java_decode'] == 'skipped') if expected_skip
                       else (row['java_decode'] == 'ok')) and row['sunrise_decode'] == 'ok'
            # A reply-only case needs Java's captured reply as its positive witness.
            row['reply_witness'] = (name not in REPLY_WITNESS or perm_level == 0
                                    or bool(row['java_replies']))
            row['cross_engine'] = decoded and row['reply_witness']
        elif perm_level == 0 and name in DECODE_SKIP_AT_PERM0:
            # Vanilla skips this packet at decode; Sunrise decodes and the handler ignores it.
            row['cross_engine'] = (
                row['java_decode'] == 'skipped' and row['sunrise_decode'] == 'ok'
                and jidx is not None and sidx is not None
                and comparable(java[:jidx]) == comparable(sun[:sidx])
                and comparable(java[jidx + 1:]) == comparable(sun[sidx + 1:]))
        else:
            row['cross_engine'] = comparable(java) == comparable(sun)
        if not row['cross_engine']:
            row['java'] = java
            row['sunrise'] = sun
        rows.append(row)
    return rows


def neutrality(binary, perm_level=0):
    """Alone == Batched == Shuffled for the permission-0 privileged sample."""
    modes = {'alone': {}, 'batched': {}, 'shuffled': {}}
    for name in NEUTRALITY_SAMPLE:
        result = run([group(name, perm_level)], f'neutral-alone-{name}', binary)
        modes['alone'][name] = result['cases'][name]
    batched = run([group(n, perm_level) for n in NEUTRALITY_SAMPLE], 'neutral-batched', binary)
    modes['batched'] = batched['cases']
    order = list(NEUTRALITY_SAMPLE)
    random.Random(0).shuffle(order)
    shuffled = run([group(n, perm_level) for n in order], 'neutral-shuffled', binary)
    modes['shuffled'] = shuffled['cases']
    rows = []
    identical = True
    for name in NEUTRALITY_SAMPLE:
        per_mode = {mode: {engine: [canonical(r) for r in modes[mode][name][engine]]
                           for engine in ('java', 'sunrise')}
                    for mode in modes}
        same = all(len({tuple(per_mode[m][e]) for m in modes}) == 1
                   for e in ('java', 'sunrise'))
        identical = identical and same
        rows.append({'name': name, 'same': same, 'modes': per_mode})
    return {'perm_level': perm_level, 'sample': NEUTRALITY_SAMPLE,
            'shuffled_order': order, 'identical': identical, 'rows': rows}


def run_matrix(names, binary, perm_level):
    """Run every selected case at one permission level and write its report."""
    suffix = f'-perm{perm_level}'
    started = time.monotonic()
    per = None
    isolated = []
    batch_failed = False
    # Movement, the teleport ack and the anvil rename run alone, after their own clean setup.
    movement = [n for n in names
                if n.startswith('move_') or n in ('accept_teleportation', 'rename_item')]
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
    behavioural = [r for r in rows if not r['decoder_only']]
    new_diffs = [r['name'] for r in behavioural if not r.get('cross_engine')]
    decoder_diffs = [r['name'] for r in rows if r['decoder_only'] and not r.get('cross_engine')]
    side_effect_mismatch = sorted(
        r['name'] for r in rows if r.get('privileged')
        and r.get('java_no_side_effect') != r.get('sunrise_no_side_effect'))
    witness_failures = sorted(
        r['name'] for r in rows
        if perm_level == 4 and not r.get('witness_ok', True))
    witnessed = [r for r in rows if r.get('privileged') and r.get('state_observable')
                 and r.get('witness')]
    # A positive control: perm-4 shows the state change on both engines, perm-0 no side effect.
    if perm_level == 0:
        permission_failures = sorted(
            r['name'] for r in witnessed
            if not (r.get('java_no_side_effect') and r.get('sunrise_no_side_effect')))
        applied = []
        refused = [r['name'] for r in witnessed if r.get('no_state_change')]
    else:
        permission_failures = sorted(
            r['name'] for r in witnessed
            if r.get('java_no_side_effect') or r.get('sunrise_no_side_effect'))
        applied = [r['name'] for r in witnessed
                   if not r.get('java_no_side_effect') and not r.get('sunrise_no_side_effect')]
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
        'domain': 'packets', 'perm_level': perm_level,
        'inventory': len(PACKETS), 'injected': len(names),
        'excluded': EXCLUDED, 'decoder_only': DECODER_ONLY, 'seconds': seconds,
        'provenance': provenance,
        'decode_ok': {'java': sum(1 for r in rows if r.get('java_decode') == 'ok'),
                      'sunrise': sum(1 for r in rows if r.get('sunrise_decode') == 'ok')},
        'cross_engine_ok': sum(1 for r in behavioural if r.get('cross_engine')),
        'decoder_ok': sum(1 for r in rows if r['decoder_only'] and r.get('cross_engine')),
        'new_diffs': new_diffs, 'decoder_diffs': decoder_diffs, 'isolated': isolated,
        'batch_failed': batch_failed, 'permission_failures': permission_failures,
        'witness_failures': witness_failures, 'rows': rows,
    }
    report['privileged'] = sorted(PRIVILEGED)
    report['privileged_no_witness'] = sorted(NO_WITNESS & PRIVILEGED)
    report['no_state_change'] = sum(1 for r in rows if r.get('no_state_change'))
    report['privileged_reply_only'] = sorted(REPLY_ONLY)
    report['privileged_refused'] = refused
    report['privileged_applied'] = applied
    report['side_effect_mismatch'] = side_effect_mismatch
    report_path = scratch(f'report-perm{perm_level}') / f'packet-report-perm{perm_level}.json'
    report_path.write_text(json.dumps(report, indent=2) + '\n', encoding='utf-8')
    print(json.dumps({k: report[k] for k in ('perm_level', 'inventory', 'injected',
                                             'seconds', 'decode_ok', 'cross_engine_ok',
                                             'decoder_ok', 'new_diffs', 'decoder_diffs',
                                             'isolated', 'batch_failed',
                                             'permission_failures', 'witness_failures')}, indent=2))
    print(json.dumps({k: report[k] for k in ('no_state_change',
                                             'privileged_refused',
                                             'privileged_applied',
                                             'privileged_reply_only',
                                             'privileged_no_witness',
                                             'side_effect_mismatch')}, indent=2))
    for row in rows:
        if not row.get('cross_engine'):
            print('DIFF', row['name'], json.dumps(row, ensure_ascii=False)[:900])
    ok = not (new_diffs or decoder_diffs or isolated or batch_failed
              or permission_failures or side_effect_mismatch or witness_failures)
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
        print(f'{len(PACKETS)} inbound play packets; {len(CASES)} injected; '
              f'{len(EXCLUDED)} excluded; {len(DECODER_ONLY)} decoder-only')
        for name in PACKETS:
            print(f'{PACKETS.index(name):2d} {name:32s}',
                  'privileged' if name in PRIVILEGED else '',
                  'decoder-only' if name in DECODER_ONLY else '',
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
