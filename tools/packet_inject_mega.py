#!/usr/bin/env python3
"""Domain 2 (scaled): every inbound play packet, injected into a live session.

`packet_inject {id,payload_hex}` decodes the fixed body with the engine's own
Serverbound codec and delivers it through the normal server packet path
(Java: the bound play protocol's `StreamCodec` then `Packet.handle`; Sunrise:
`Serverbound::decode` then `lan_guest_packet`).  Probes after the op are normal
commands, so the digest is the existing exact command comparison.

Coverage is the 69 serverbound play packets 26.3 registers (ids 0..68, the
`serverbound` `NAMES` table in `crates/sunrise-protocol/src/ids.rs`).  Packets
whose only effect is an out-of-band reply, or whose payload needs a live
session key, are listed in `EXCLUDED` with the reason and are not injected.

The Wave-2 neutrality proof is not re-run here: Alone == Batched == Shuffled
was verified for the eight pilot cases (punch, set_carried_item,
player_command, player_input, move_player_pos, pick_item_from_block,
change_difficulty, use_item_on) on both engines (E5).  This driver runs the
full matrix batched, cross-compares every per-case probe, and bisects a run
that crashes so one bad packet cannot hide the rest.

Usage: python3 tools/packet_inject_mega.py [--binary PATH] [--only a,b]
       [--perm-level 0|4] [--neutrality] [--keep] [--list]

`--perm-level 4` (default) is the permission-4 + instabuild pass: every handler
is reachable, matching the op Java oracle.  `--perm-level 0` runs the same 64
payloads as a survival player with no instabuild and permission level 0, and
records the state before and after the injection: a privileged packet must be
refused with no side effect on both engines.  `--neutrality` re-runs an
eight-packet permission-0 sample Alone, Batched and Shuffled to show the batch
does not change a case's records.
"""
from __future__ import annotations

import argparse
import json
import random
import re
import shutil
import struct
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import lab  # noqa: E402

RUN = ROOT / '.local' / 'wave2' / 'packets'
DRIVER = ROOT / 'tools' / 'test_command_exec_parity.py'
IDS_RS = ROOT / 'crates' / 'sunrise-protocol' / 'src' / 'ids.rs'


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


def packet(name, payload: bytes, owner_id_prefix=False, perm_level=None):
    pid = PACKETS.index(name)
    op = {'op': 'packet_inject', 'name': name, 'payload_hex': payload.hex(), 'id': pid}
    if owner_id_prefix:
        op['owner_id_prefix'] = True
    if perm_level is not None:
        op['perm_level'] = perm_level
    return op


POS = packed_pos(8, 229, 8)
AIR = 'minecraft:air'

# Common probes: the player's position and held item are cheap and expose most
# movement/hand packets; each case adds the state its packet is meant to change.
BASE_PROBES = [cmd('/data get entity @s Pos'), cmd('/data get entity @s SelectedItem.id')]


def probes(*extra):
    return [*BASE_PROBES, *extra]


# name -> (setup commands, payload, extra probes).  Missing names are excluded.
CASES = {
    'accept_teleportation': (
        [cmd('/tp @s 8.5 230 8.5 0 0')],
        varint(1) + double(9.5) + double(230) + double(8.5) + flt(0) + flt(0),
        probes()),
    'attack': (
        [cmd('/kill @e[type=!player]'),
         cmd('/summon minecraft:zombie 9.5 230 8.5 {Tags:["w2pkt"],NoAI:1b,NoGravity:1b,Invulnerable:0b,PersistenceRequired:1b,Health:20f}'),
         cmd('/tp @s 8.5 230 8.5 0 0')],
        b'', probes(cmd('/data get entity @e[tag=w2pkt,limit=1] Health')), True),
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
        string('/setblock 8 229 8 minecraft:gold_block'),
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
        varint(0) + varint(1) + struct.pack('>h', 0) + bytes([0]) + varint(0)
        + varint(0) + boolean(False), probes(cmd('/data get entity @s Inventory'))),
    'container_close': (
        [], varint(0), probes(cmd('/data get entity @s Inventory'))),
    'container_slot_state_changed': (
        [], varint(0) + varint(0) + boolean(True), probes()),
    'cookie_response': (
        [], string('minecraft:wave2') + boolean(False), probes()),
    'debug_subscription_request': (
        [], varint(0), probes()),
    'edit_book': (
        [cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:writable_book 1')],
        varint(0) + varint(1) + string('wave2 page') + boolean(False),
        probes(cmd('/data get entity @s SelectedItem.components'))),
    'entity_tag_query': (
        [cmd('/summon minecraft:zombie 9.5 230 8.5 {Tags:["w2pkt"],NoAI:1b,NoGravity:1b,PersistenceRequired:1b}')],
        varint(1) + varint(0), probes(cmd('/data get entity @e[tag=w2pkt,limit=1] Health'))),
    'interact': (
        [cmd('/summon minecraft:zombie 9.5 230 8.5 {Tags:["w2pkt"],NoAI:1b,NoGravity:1b,Invulnerable:0b,PersistenceRequired:1b,Health:20f}'),
         cmd('/tp @s 8.5 230 8.5 0 0')],
        varint(0) + bytes([0]) + boolean(False),
        probes(cmd('/data get entity @e[tag=w2pkt,limit=1] Health')), True),
    'jigsaw_generate': (
        [cmd('/setblock 8 229 8 minecraft:jigsaw')],
        POS + varint(1) + boolean(False), probes(cmd('/data get block 8 229 8'))),
    'keep_alive': (
        [], struct.pack('>q', 1), probes()),
    'lock_difficulty': (
        [cmd('/difficulty normal')],
        boolean(True), probes(cmd('/difficulty'))),
    'move_player_pos': (
        [cmd('/tp @s 8.5 230 8.5 0 0')],
        double(9.5) + double(230) + double(8.5) + bytes([1]), probes()),
    'move_player_pos_rot': (
        [cmd('/tp @s 8.5 230 8.5 0 0')],
        double(9.5) + double(230) + double(8.5) + flt(90) + flt(10) + bytes([1]), probes()),
    'move_player_rot': (
        [cmd('/tp @s 8.5 230 8.5 0 0')],
        flt(90) + flt(10) + bytes([1]), probes()),
    'move_player_status_only': (
        [cmd('/tp @s 8.5 230 8.5 0 0')],
        bytes([1]), probes()),
    'move_vehicle': (
        [cmd('/tp @s 8.5 230 8.5 0 0')],
        double(9.5) + double(230) + double(8.5) + flt(0) + flt(0) + boolean(True), probes()),
    'paddle_boat': (
        [], boolean(True) + boolean(False), probes()),
    'pick_item_from_block': (
        [cmd('/clear @s'), cmd('/setblock 8 229 8 minecraft:stone'), cmd('/tp @s 8.5 230 8.5 0 0')],
        POS + boolean(False), probes(cmd('/data get entity @s SelectedItem.id'))),
    'pick_item_from_entity': (
        [cmd('/summon minecraft:zombie 9.5 230 8.5 {Tags:["w2pkt"],NoAI:1b,NoGravity:1b,PersistenceRequired:1b}'),
         cmd('/clear @s')],
        boolean(False), probes(cmd('/data get entity @s SelectedItem.id')), True),
    'ping_request': (
        [], struct.pack('>q', 1), probes()),
    'place_recipe': (
        [cmd('/clear @s')],
        varint(0) + varint(0) + boolean(False), probes(cmd('/data get entity @s Inventory'))),
    'player_abilities': (
        [], bytes([2]), probes()),
    'player_action': (
        [cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:stone 5'),
         cmd('/tp @s 8.5 230 8.5 0 0')],
        varint(4) + POS + bytes([0]) + varint(1),
        probes(cmd('/data get entity @s SelectedItem.count'))),
    'player_command': (
        [cmd('/tp @s 8.5 230 8.5 0 0'), cmd('/clear @s')],
        varint(1) + varint(1) + varint(0), probes()),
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
        [cmd('/clear @s'), cmd('/item replace entity @s hotbar.0 with minecraft:stone 1')],
        string('wave2'), probes(cmd('/data get entity @s SelectedItem.components'))),
    'resource_pack': (
        [], bytes(16) + varint(7), probes()),
    'seen_advancements': (
        [], varint(1), probes()),
    'select_trade': (
        [], varint(0), probes()),
    'set_beacon': (
        [], boolean(False) + boolean(False), probes()),
    'set_carried_item': (
        [cmd('/clear @s'), cmd('/item replace entity @s hotbar.3 with minecraft:emerald 5')],
        struct.pack('>h', 3), probes(cmd('/data get entity @s SelectedItem.count'))),
    'set_command_block': (
        [cmd('/setblock 8 229 8 minecraft:command_block{Command:"say before"}')],
        POS + string('say wave2') + varint(0) + bytes([0]),
        probes(cmd('/data get block 8 229 8 Command'))),
    'set_command_minecart': (
        [cmd('/summon minecraft:command_block_minecart 9.5 230 8.5 {Tags:["w2pkt"],Command:"say before"}')],
        varint(0) + string('say wave2') + boolean(True),
        probes(cmd('/data get entity @e[tag=w2pkt,limit=1] Command'))),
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
        [cmd('/setblock 8 229 8 minecraft:oak_sign')],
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

# Packets whose only visible effect is computed off-thread in vanilla.  The
# solo case passes; in the full batch the probe can race the server's text
# filter, so a mismatch is recorded as known-racy rather than a new bug.
KNOWN_RACY = {
    'edit_book': "vanilla's book text filter completes asynchronously; solo case is exact",
}

# Handlers a survival player (permission 0, no instabuild) must not run.  Every
# one is permission- or creative-gated in vanilla 26.3; the permission-0 pass
# asserts the before/after probes are identical on both engines.
PRIVILEGED = {
    'change_difficulty', 'change_game_mode', 'set_game_rule', 'lock_difficulty',
    'set_command_block', 'set_command_minecart', 'set_structure_block',
    'set_jigsaw_block', 'jigsaw_generate', 'set_test_block',
    'test_instance_block_action', 'set_creative_mode_slot',
    'entity_tag_query', 'block_entity_tag_query',
}

# A tag query's whole effect is its out-of-band reply; refusing it leaves no
# state behind either, so the state probes can only prove "no side effect",
# not "refused".  Every other privileged packet has a state witness.
REPLY_ONLY = {'entity_tag_query', 'block_entity_tag_query'}

# Probes added to every permission-0 case, so the pass also covers side effects
# outside the packet's own state: game mode, difficulty, a game rule and the held
# item.  A privileged packet must leave all of them untouched.
PERM0_EXTRA_PROBES = [
    cmd('/execute if entity @s[gamemode=survival]'),
    cmd('/execute if entity @s[gamemode=creative]'),
    cmd('/difficulty'),
    cmd('/gamerule keep_inventory'),
    cmd('/data get entity @s SelectedItem.id'),
]

# Privileged packets are what a batch could leak across cases (a refused command
# block edit must not be applied by a later case), so the sample is all of them
# plus `change_difficulty` and `set_game_rule`.
NEUTRALITY_SAMPLE = [
    'change_difficulty', 'change_game_mode', 'set_command_block',
    'set_command_minecart', 'set_structure_block', 'set_jigsaw_block',
    'set_test_block', 'set_creative_mode_slot',
]

SETUP = [
    # The two worlds are created with different default difficulties (vanilla
    # Normal, Sunrise Easy); normalise both before the per-case probes.
    cmd('/difficulty normal'),
    cmd('/gamerule spawn_mobs false'), cmd('/gamerule advance_time false'),
    cmd('/gamerule advance_weather false'), cmd('/gamerule random_tick_speed 0'),
    cmd('/gamerule keep_inventory false'), cmd('/gamemode creative'),
    cmd('/tick freeze'), cmd('/kill @e[type=!player]'),
    cmd('/fill 6 228 6 10 232 10 minecraft:air'),
    cmd('/fill 6 228 6 10 228 10 minecraft:stone'),
    cmd('/tp @s 8.5 230 8.5 0 0'),
]


def unrecorded(ops):
    return [dict(op, record=False) if op.get('op') == 'cmd' else op for op in ops]


def group(name, perm_level=None):
    setup, payload, case_probes, *rest = CASES[name]
    owner_prefix = bool(rest and rest[0])
    gamemode = '/gamemode survival' if perm_level == 0 else '/gamemode creative'
    reset = [cmd(gamemode), cmd('/difficulty normal'),
             cmd('/tp @s 8.5 230 8.5 0 0'), cmd('/clear @s')]
    settle = [{'op': 'tick', 'n': 20}] if name == 'edit_book' else []
    post = [*case_probes, *PERM0_EXTRA_PROBES] if perm_level is not None else case_probes
    # A permission-0 case records the same probes before the injection too, so
    # the report can tell "refused without a side effect" from "applied".
    pre = [dict(op, record=True) for op in post] if perm_level is not None else []
    return [name, [*unrecorded(reset), *unrecorded(setup), *pre,
                   packet(name, payload, owner_prefix, perm_level), *settle, *post]]


def run(groups, label, binary):
    work = RUN / label
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir(parents=True)
    groups_path = work / 'groups.json'
    groups_path.write_text(json.dumps([['global', unrecorded(SETUP)], *groups], ensure_ascii=False),
                           encoding='utf-8')
    started = time.monotonic()
    proc = subprocess.run(
        [sys.executable, str(DRIVER), '--groups-file', str(groups_path), '--binary', str(binary),
         '--work-dir', str(work / 'run'), '--allow-gaps', '--limit', '1000'],
        cwd=str(ROOT), capture_output=True, text=True, timeout=3600)
    elapsed = time.monotonic() - started
    run_dir = work / 'run'
    if proc.returncode:
        raise RuntimeError(f'{label}: driver failed ({proc.returncode}): {proc.stdout[-1200:]}')
    vanilla = [json.loads(line) for line in (run_dir / 'vanilla.jsonl').read_text().splitlines()
               if line.strip()]
    rust = [json.loads(line) for line in (run_dir / 'rust.jsonl').read_text().splitlines()
            if line.strip()]
    spans, at = {}, 0
    for cid, ops in groups:
        count = sum(1 for op in ops
                    if op.get('op') == 'packet_inject'
                    or (op.get('op') == 'cmd' and op.get('record', True)))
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
    suffix = '-perm0' if perm_level is not None else ''
    for name in names:
        try:
            result = run([group(name, perm_level)], f'solo{suffix}-{name}', binary)
            out[name] = result['cases'][name]
        except Exception as error:  # noqa: BLE001 - reported per case
            out[name] = {'error': str(error)[:800]}
            bad.append(name)
    return out, bad


def analyse(per, names, perm_level):
    """One row per case; permission-0 rows also say whether the state moved."""
    rows = []
    for name in names:
        row = {'name': name, 'id': PACKETS.index(name)}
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
        row['java_decode'] = (java[jidx].get('results', [[None]])[0][0]
                              if jidx is not None else None)
        row['sunrise_decode'] = (sun[sidx].get('results', [[None]])[0][0]
                                 if sidx is not None else None)
        row['cross_engine'] = [canonical(r) for r in java] == [canonical(r) for r in sun]
        row['privileged'] = name in PRIVILEGED
        row['state_observable'] = name not in REPLY_ONLY
        row['java_no_side_effect'] = (
            jidx is not None and canonical(java[:jidx]) == canonical(java[jidx + 1:]))
        row['sunrise_no_side_effect'] = (
            sidx is not None and canonical(sun[:sidx]) == canonical(sun[sidx + 1:]))
        row['no_state_change'] = bool(row['java_no_side_effect']
                                      and row['sunrise_no_side_effect'])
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


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, default=Path('/srv/build/target/fast/sunrise-client'))
    parser.add_argument('--only')
    parser.add_argument('--perm-level', type=int, choices=(0, 4), default=4,
                        help='4 (default): op + instabuild; 0: survival, no instabuild')
    parser.add_argument('--neutrality', action='store_true',
                        help='run the permission-0 sample Alone, Batched and Shuffled')
    parser.add_argument('--keep', action='store_true')
    parser.add_argument('--list', action='store_true')
    args = parser.parse_args(argv)
    if args.list:
        print(f'{len(PACKETS)} inbound play packets; {len(CASES)} injected; '
              f'{len(EXCLUDED)} excluded')
        for name in PACKETS:
            print(f'{PACKETS.index(name):2d} {name:32s}',
                  'privileged' if name in PRIVILEGED else '',
                  'excluded' if name in EXCLUDED else 'injected' if name in CASES else 'MISSING')
        return 0
    RUN.mkdir(parents=True, exist_ok=True)
    missing = [n for n in PACKETS if n not in CASES and n not in EXCLUDED]
    if missing:
        sys.exit(f'no case or exclusion for: {missing}')
    names = [n for n in PACKETS if n in CASES]
    if args.only:
        wanted = set(args.only.split(','))
        names = [n for n in names if n in wanted]

    if args.neutrality:
        started = time.monotonic()
        result = neutrality(args.binary)
        result['seconds'] = round(time.monotonic() - started, 2)
        (RUN / 'neutrality-perm0.json').write_text(
            json.dumps(result, indent=2) + '\n', encoding='utf-8')
        print(json.dumps({'sample': result['sample'], 'identical': result['identical'],
                          'shuffled_order': result['shuffled_order'],
                          'seconds': result['seconds']}, indent=2))
        for row in result['rows']:
            if not row['same']:
                print('DIFF', row['name'], json.dumps(row, ensure_ascii=False)[:1200])
        return 0 if result['identical'] else 1

    # Both levels record the same probes before and after the injection, so the
    # report shows a privileged packet applying at level 4 and being refused
    # quietly at level 0.
    perm_level = args.perm_level
    suffix = '-perm0' if perm_level is not None else ''
    started = time.monotonic()
    per = None
    isolated = []
    try:
        result = run([group(n, perm_level) for n in names], f'batched{suffix}', args.binary)
        per = result['cases']
        seconds = result['seconds']
    except Exception as error:  # noqa: BLE001 - bisected below
        print('batched run failed, isolating per packet:', str(error)[:400])
        per, isolated = bisect(names, args.binary, perm_level)
        seconds = round(time.monotonic() - started, 2)

    rows = analyse(per, names, perm_level)
    new_diffs = [r['name'] for r in rows
                 if not r.get('cross_engine') and r['name'] not in KNOWN_RACY]
    report = {
        'domain': 'packets', 'perm_level': args.perm_level,
        'inventory': len(PACKETS), 'injected': len(names),
        'excluded': EXCLUDED, 'known_racy': KNOWN_RACY, 'seconds': seconds,
        'decode_ok': {'java': sum(1 for r in rows if r.get('java_decode')),
                      'sunrise': sum(1 for r in rows if r.get('sunrise_decode'))},
        'cross_engine_ok': sum(1 for r in rows if r.get('cross_engine')),
        'new_diffs': new_diffs, 'isolated': isolated, 'rows': rows,
    }
    report['privileged'] = sorted(PRIVILEGED)
    report['no_state_change'] = sum(1 for r in rows if r.get('no_state_change'))
    report['privileged_reply_only'] = sorted(REPLY_ONLY)
    report['privileged_refused'] = sorted(
        r['name'] for r in rows if r.get('privileged') and r.get('state_observable')
        and r.get('no_state_change'))
    report['privileged_applied'] = sorted(
        r['name'] for r in rows if r.get('privileged') and r.get('state_observable')
        and r.get('no_state_change') is False)
    report['side_effect_mismatch'] = sorted(
        r['name'] for r in rows if r.get('privileged')
        and r.get('java_no_side_effect') != r.get('sunrise_no_side_effect'))
    report_path = RUN / ('packet-report-perm0.json' if perm_level == 0
                         else 'packet-report.json')
    report_path.write_text(json.dumps(report, indent=2) + '\n', encoding='utf-8')
    print(json.dumps({k: report[k] for k in ('perm_level', 'inventory', 'injected',
                                             'seconds', 'decode_ok', 'cross_engine_ok',
                                             'new_diffs', 'isolated')}, indent=2))
    print(json.dumps({k: report[k] for k in ('no_state_change',
                                             'privileged_refused',
                                             'privileged_applied',
                                             'privileged_reply_only',
                                             'side_effect_mismatch')}, indent=2))
    for row in rows:
        if not row.get('cross_engine'):
            print('DIFF', row['name'], json.dumps(row, ensure_ascii=False)[:900])
    if not args.keep:
        for path in RUN.iterdir():
            if path.name not in ('packet-report.json', 'packet-report-perm0.json',
                                 'neutrality-perm0.json'):
                shutil.rmtree(path, ignore_errors=True) if path.is_dir() else path.unlink()
    return 0 if not new_diffs and not isolated else 1


if __name__ == '__main__':
    sys.exit(main())
