#!/usr/bin/env python3
"""Parametric parity-matrix generator.

Consumes only prepared local data from one checkout root (no external checkout,
no Mojang files copied or committed):

* <root>/.local/sunrise-client/26.3/facts.json        every block state variant
* .../block-behaviours.json                           block -> implementation class
* .../entity-types.json                               summonable entity ids
* <root>/.local/minecraft/26.3/sources/server         decompiled 26.3 sources

``<root>`` comes from ``--root`` / ``SUNRISE_ROOT`` / the git toplevel and is
resolved once in ``main`` (never captured at import). Generated matrices and
mega-harnesses go to ``<root>/.local/turbo/`` (gitignored), and the nightly
entry point is the tracked ``tools/test_parity_matrix_parity.py``.

Every generated case starts from a recorded identity witness (the setup really
happened), pairs before/after probes whose delta depends on the tested
operation, and can declare an intended transition (``require_any``) that must
fire in vanilla. Matrices that use ``random_tick`` need the harness op from
#7963; ``--list`` never needs it.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import sys

try:
    from tools import parity_paths
except ImportError:  # executed as `python3 tools/gen_parity_matrix.py`
    import parity_paths

ROOT = Path(__file__).resolve().parents[1]
SPACING = 16
Y = 200
Z = 0
# The random_tick op (and its vanilla two-draw fluid kernel) lands with #7963.
HARNESS_OPS = {'random_tick': '#7963'}
_RANDOM_TICK_DOMAINS = frozenset({'random_tick', 'random_tick_scale', 'random_tick_rest'})
_RUNTIME = {}


def configure(root):
    """Bind prepared inputs, sources and output to one checkout root."""
    base = parity_paths.resolve_root(root)
    sources = base / '.local/minecraft/26.3/sources/server'
    _RUNTIME.update(root=base,
                    out=base / '.local' / 'turbo',
                    prepared=parity_paths.prepared(base),
                    sources=sources,
                    be=sources / 'net/minecraft/world/level/block/entity')
    return base


def runtime():
    if 'root' not in _RUNTIME:
        configure(ROOT)
    return _RUNTIME


def load(path):
    return json.loads(Path(path).read_text(encoding='utf-8'))


def cmd(text, label, record=True, expect_result=None):
    op = {'op': 'cmd', 'cmd': text, 'label': label}
    if not record:
        op['record'] = False
    if expect_result is not None:
        op['expect_result'] = expect_result
    return op


def setup(text, label):
    return cmd(text, label, record=False)


def witness(text, label):
    """A recorded positive observation: the setup or intended transition really happened."""
    return cmd(text, label, expect_result=1)


class Builder:
    def __init__(self, facts, behaviours, entities):
        self.facts = facts
        self.behaviours = {b['name']: b for b in behaviours['blocks']}
        self.entity_types = entities
        self.entity_ids = sorted(entities)
        self.variants = {}
        self.defaults = dict(facts['defaults'])
        for name, _air, _liquid, _desc, data in facts['states']:
            props = data.get('properties')
            if props:
                self.variants.setdefault(name, []).append(props)
        self.block_class = {}
        for b in behaviours['blocks']:
            if b['class']:
                self.block_class[b['name']] = b['class'][0]
        self.batch = []

    def id(self, name):
        return name if ':' in name else 'minecraft:' + name

    def variant_text(self, props):
        return '[' + ','.join(f'{k}={v}' for k, v in sorted(props.items())) + ']'

    def add(self, cid, label, kind, ops, cls, wave1=False, require_any=None):
        plot = len(self.batch)
        x = plot * SPACING
        cluster = {
            'id': cid,
            'label': label,
            'kind': kind,
            'plot': plot,
            'origin': [x, Y, Z],
            'source_cluster': cls,
            'wave1_ready': wave1,
            'ops': ops,
        }
        if require_any:
            cluster['require_any'] = list(require_any)
        self.batch.append(cluster)

    def pos(self, plot, dx=4, dz=5, dy=0):
        x = plot * SPACING
        return x + dx, Y + dy, Z + dz

    def sel(self, plot, eid=None, dx=0, dz=0, w=14, h=8):
        x = plot * SPACING
        kind = f'type={eid},' if eid else ''
        return f'@e[{kind}x={x + dx},y={Y - 1},z={Z + dz},dx={w},dy={h},dz={w},limit=1]'



# Placement recomputes these when a block is put down (no power, no water, no neighbour).
DYNAMIC_TRUE_PROPS = {'waterlogged', 'powered', 'lit', 'triggered', 'conditional',
                      'signal_fire', 'in_wall', 'hanging'}


def stable_variant(props):
    """A variant a bare /setblock leaves alone, so its identity witness can prove the round-trip."""
    return not any(props.get(key) == 'true' for key in DYNAMIC_TRUE_PROPS)


def block_state_clusters(b: Builder, limit=None):
    picks = [
        ('minecraft:iron_bars', 'IronBarsBlock', 'bars', True),
        ('minecraft:oak_fence', 'FenceBlock', 'fence', False),
        ('minecraft:cobblestone_wall', 'WallBlock', 'wall', False),
        ('minecraft:glass_pane', 'IronBarsBlock', 'pane', False),
        ('minecraft:oak_stairs', 'StairBlock', 'stairs', False),
        ('minecraft:oak_door', 'DoorBlock', 'door', False),
        ('minecraft:oak_trapdoor', 'TrapDoorBlock', 'trapdoor', False),
        ('minecraft:redstone_wire', 'RedstoneWireBlock', 'wire', False),
        ('minecraft:rail', 'RailBlock', 'rail', False),
        ('minecraft:powered_rail', 'PoweredRailBlock', 'powered-rail', False),
        ('minecraft:repeater', 'RepeaterBlock', 'repeater', False),
        ('minecraft:comparator', 'ComparatorBlock', 'comparator', False),
        ('minecraft:lever', 'LeverBlock', 'lever', False),
        ('minecraft:oak_fence_gate', 'FenceGateBlock', 'gate', False),
        ('minecraft:candle', 'CandleBlock', 'candle', False),
        ('minecraft:glow_lichen', 'MultifaceBlock', 'multiface', False),
    ]
    for block, cls, slug, wave1 in (picks if limit is None else picks[:limit]):
        variants = [v for v in b.variants.get(block) or [] if stable_variant(v)]
        if len(variants) < 2:
            continue
        plot = len(b.batch)
        x, y, z = b.pos(plot)
        ops = []
        chosen = [variants[0], variants[-1]]
        for i, props in enumerate(chosen):
            text = b.variant_text(props)
            ops.append(setup(f'/setblock {x} {y} {z} {block}{text}', f'set-{slug}-{i}'))
            ops.append(witness(f'/execute if block {x} {y} {z} {block}{text}',
                               f'{slug}-identity-{i}'))
            if i:
                old = b.variant_text(chosen[0])
                if old != text:
                    ops.append(witness(f'/execute unless block {x} {y} {z} {block}{old}',
                                       f'{slug}-changed'))
        ops.append(cmd(f'/setblock {x} {y} {z} minecraft:air', f'clear-{slug}'))
        b.add(f'blocks:{slug}', f'{block} property round-trip', 'block', ops, cls, wave1)


def update_shape_clusters(b: Builder, limit=None):
    cases = [
        ('minecraft:iron_bars', 'IronBarsBlock', 'bars', 'stone', 'east'),
        ('minecraft:oak_fence', 'FenceBlock', 'fence', 'stone', 'east'),
        ('minecraft:cobblestone_wall', 'WallBlock', 'wall', 'stone', 'east'),
        ('minecraft:glass_pane', 'IronBarsBlock', 'pane', 'stone', 'east'),
        ('minecraft:redstone_wire', 'RedstoneWireBlock', 'wire', 'redstone_block', 'power'),
    ]
    for block, cls, slug, support, prop in (cases if limit is None else cases[:limit]):
        values = sorted({props[prop] for props in b.variants.get(block, []) if prop in props})
        if prop != 'power' and not values:
            continue
        if prop == 'power':
            off, on = '0', '15'
        elif {'false', 'true'} <= set(values):
            off, on = 'false', 'true'
        elif 'none' in values:
            off, on = 'none', 'low' if 'low' in values else values[-1]
        else:
            off, on = values[0], values[-1]
        plot = len(b.batch)
        x, y, z = b.pos(plot)
        sx = x + 1
        ops = []
        if prop == 'power':
            ops.append(setup(f'/setblock {x} {y} {z} {block}', f'set-{slug}'))
            ops.append(witness(f'/execute if block {x} {y} {z} {block}[power=0]', f'{slug}-power-before'))
            ops.append(setup(f'/setblock {sx} {y} {z} {support}', f'support-{slug}'))
            ops.append({'op': 'tick', 'n': 2, 'record': True})
            ops.append(witness(f'/execute if block {x} {y} {z} {block}[power=15]', f'{slug}-power-after'))
            ops.append(setup(f'/setblock {sx} {y} {z} minecraft:air', f'unset-{slug}'))
            ops.append({'op': 'tick', 'n': 2, 'record': True})
            ops.append(witness(f'/execute if block {x} {y} {z} {block}[power=0]', f'{slug}-power-restored'))
        else:
            ops.append(setup(f'/setblock {x} {y} {z} {block}[{prop}={off}]', f'set-{slug}'))
            ops.append(witness(f'/execute if block {x} {y} {z} {block}[{prop}={off}]', f'{slug}-neighbour-before'))
            ops.append(setup(f'/setblock {sx} {y} {z} {support}', f'support-{slug}'))
            ops.append({'op': 'tick', 'n': 2, 'record': True})
            ops.append(witness(f'/execute if block {x} {y} {z} {block}[{prop}={on}]', f'{slug}-neighbour-after'))
            ops.append(setup(f'/setblock {sx} {y} {z} minecraft:air', f'unset-{slug}'))
            ops.append({'op': 'tick', 'n': 2, 'record': True})
            ops.append(witness(f'/execute if block {x} {y} {z} {block}[{prop}={off}]', f'{slug}-neighbour-restored'))
        ops.append(cmd(f'/setblock {x} {y} {z} minecraft:air', f'clear-{slug}'))
        b.add(f'update:{slug}', f'{block} neighbor update', 'block_update', ops, cls)

    # Piston extension/retraction through a redstone block.
    piston_cases = [
        ('minecraft:piston', 'PistonBaseBlock', 'piston', 'east'),
        ('minecraft:sticky_piston', 'PistonBaseBlock', 'sticky-piston', 'east'),
    ]
    for block, cls, slug, facing in (piston_cases if limit is None else piston_cases[:max(0, limit - len(cases))]):
        plot = len(b.batch)
        x, y, z = b.pos(plot)
        ops = [
            setup(f'/setblock {x} {y} {z} {block}[facing={facing},extended=false]', f'set-{slug}'),
            witness(f'/execute if block {x} {y} {z} {block}[extended=false]', f'{slug}-extended-before'),
            setup(f'/setblock {x - 1} {y} {z} minecraft:redstone_block', f'power-{slug}'),
            {'op': 'tick', 'n': 3, 'record': True},
            witness(f'/execute if block {x} {y} {z} {block}[extended=true]', f'{slug}-extended-after'),
            witness(f'/execute if block {x + 1} {y} {z} minecraft:piston_head[facing={facing}]',
                    f'{slug}-head'),
            setup(f'/setblock {x - 1} {y} {z} minecraft:air', f'unpower-{slug}'),
            {'op': 'tick', 'n': 3, 'record': True},
            witness(f'/execute if block {x} {y} {z} {block}[extended=false]', f'{slug}-extended-restored'),
            witness(f'/execute unless block {x + 1} {y} {z} minecraft:piston_head', f'{slug}-head-gone'),
        ]
        b.add(f'update:{slug}', f'{block} extend/retract', 'block_update', ops, cls)

    # Trapdoor and fence gate: power yourself by the block above/below.
    gate_cases = [] if limit is not None else [
        ('minecraft:oak_trapdoor', 'TrapDoorBlock', 'trapdoor', 'open', 'redstone_block'),
        ('minecraft:oak_fence_gate', 'FenceGateBlock', 'gate', 'open', 'redstone_block'),
    ]
    for block, cls, slug, prop, support in gate_cases:
        plot = len(b.batch)
        x, y, z = b.pos(plot)
        ops = [
            setup(f'/setblock {x} {y} {z} {block}[{prop}=false]', f'set-{slug}'),
            witness(f'/execute if block {x} {y} {z} {block}[{prop}=false]', f'{slug}-open-before'),
            setup(f'/setblock {x} {y + 1} {z} {support}', f'power-{slug}'),
            {'op': 'tick', 'n': 2, 'record': True},
            witness(f'/execute if block {x} {y} {z} {block}[{prop}=true]', f'{slug}-open-after'),
            setup(f'/setblock {x} {y + 1} {z} minecraft:air', f'unpower-{slug}'),
            {'op': 'tick', 'n': 2, 'record': True},
            witness(f'/execute if block {x} {y} {z} {block}[{prop}=false]', f'{slug}-open-restored'),
        ]
        b.add(f'update:{slug}', f'{block} redstone update', 'block_update', ops, cls)


_KIND = {'getIntOr': 'int', 'getFloatOr': 'float', 'getBooleanOr': 'bool', 'getLongOr': 'long',
         'getStringOr': 'string', 'getIntArray': 'intarray', 'getListOrEmpty': 'list'}
_GET_RE = re.compile(r'\b(getIntOr|getFloatOr|getBooleanOr|getLongOr|getStringOr|getIntArray|getListOrEmpty)\("([A-Za-z0-9_]+)"')
_SUPER_RE = re.compile(r'\bclass\s+\w+\s+extends\s+([A-Za-z0-9_]+)')
_LOAD_RE = re.compile(r'\bvoid\s+loadAdditional\s*\(')


def _method_body(text, signature):
    """Brace-matched body of the first method a signature regex finds, or None."""
    match = signature.search(text)
    if not match:
        return None
    start = text.find('{', match.end())
    if start < 0:
        return None
    depth = 0
    for index in range(start, len(text)):
        char = text[index]
        if char == '{':
            depth += 1
        elif char == '}':
            depth -= 1
            if depth == 0:
                return text[start + 1:index]
    return None


def _be_file(cls: str):
    """Locate a block-entity source from a block class name or a BE class name."""
    directory = runtime()['be']
    for name in (cls, cls + 'Entity'):
        path = directory / f'{name}.java'
        if path.exists():
            return path
        for nested in sorted(directory.glob(f'*/{name}.java')):
            return nested
    return None


_SAVE_RE = re.compile(r'\bvoid\s+saveAdditional\s*\(')
_WRITE_RE = re.compile(r'\b(?:putInt|putLong|putFloat|putDouble|putBoolean|putString|store|putIntArray)'
                       r'\("([A-Za-z0-9_]+)"')


def _unconditional_keys(body):
    """String keys written at the save method's own brace level: those always reach the wire."""
    keys, depth = set(), 0
    for index, char in enumerate(body):
        if char == '{':
            depth += 1
        elif char == '}':
            depth = max(0, depth - 1)
    # Re-walk with positions so a write inside an `if` block (depth > 0) is excluded.
    positions = []
    depth = 0
    for index, char in enumerate(body):
        if char == '{':
            depth += 1
        elif char == '}':
            depth = max(0, depth - 1)
        elif char.isalpha() and depth == 0:
            positions.append(index)
    for match in _WRITE_RE.finditer(body):
        # The write is unconditional when no brace is open before it.
        prefix = body[:match.start()]
        if prefix.count('{') == prefix.count('}'):
            keys.add(match.group(1))
    return keys


def extract_be_keys(source: Path):
    """NBT payload keys the class loads and always saves, never a static pos helper."""
    text = source.read_text(encoding='utf-8', errors='ignore')
    body = _method_body(text, _LOAD_RE)
    if body is None:
        return {}
    saved = _unconditional_keys(_method_body(text, _SAVE_RE) or '')
    keys = {}
    for match in _GET_RE.finditer(body):
        kind, key = match.group(1), match.group(2)
        if key in saved:
            keys.setdefault(key, _KIND[kind])
    return keys


def extract_be_keys_inherited(source: Path, _seen=None):
    """Keys this class and every superclass load in `loadAdditional` (Furnace picks up AbstractFurnace)."""
    seen = _seen or set()
    if source in seen or not source.exists():
        return {}
    seen.add(source)
    text = source.read_text(encoding='utf-8', errors='ignore')
    keys = extract_be_keys(source)
    match = _SUPER_RE.search(text)
    if match:
        parent = runtime()['be'] / f'{match.group(1)}.java'
        if parent.exists():
            for key, kind in extract_be_keys_inherited(parent, seen).items():
                keys.setdefault(key, kind)
    return keys


def be_has_items(source: Path):
    """True when the class or a superclass loads its container slots."""
    for name in [source.name, *_seen_supers(source)]:
        path = runtime()['be'] / name
        if path.exists() and 'ContainerHelper.loadAllItems' in path.read_text(encoding='utf-8', errors='ignore'):
            return True
    return False


def _seen_supers(source: Path):
    out, path, guard = [], source, 0
    while path and path.exists() and guard < 12:
        guard += 1
        text = path.read_text(encoding='utf-8', errors='ignore')
        match = _SUPER_RE.search(text)
        if not match:
            break
        path = runtime()['be'] / f'{match.group(1)}.java'
        out.append(path.name)
    return out


def snbt_value(kind, index):
    if kind == 'int':
        return str(7 + index)
    if kind == 'long':
        return f'{11 + index}L'
    if kind == 'float':
        return '0.5f'
    if kind == 'bool':
        return '1b'
    if kind == 'string':
        return '"turbo"'
    if kind == 'intarray':
        return f'[I;{index + 1},{index + 2},{index + 3},{index + 4}]'
    return None


COOKERS = {'CampfireBlock', 'SoulCampfireBlock', 'SmokerBlock', 'BlastFurnaceBlock', 'FurnaceBlock'}


def block_entity_clusters(b: Builder, limit=None, picks=None, tick_n=1):
    picks = picks or [
        'minecraft:furnace', 'minecraft:blast_furnace', 'minecraft:smoker',
        'minecraft:brewing_stand', 'minecraft:campfire', 'minecraft:soul_campfire',
        'minecraft:beehive', 'minecraft:bee_nest', 'minecraft:jukebox',
        'minecraft:lectern', 'minecraft:barrel', 'minecraft:chest',
        'minecraft:trapped_chest', 'minecraft:hopper', 'minecraft:dispenser',
        'minecraft:dropper', 'minecraft:chiseled_bookshelf', 'minecraft:decorated_pot',
        'minecraft:crafter', 'minecraft:trial_spawner', 'minecraft:vault',
        'minecraft:beacon', 'minecraft:conduit', 'minecraft:structure_block',
        'minecraft:command_block', 'minecraft:comparator', 'minecraft:daylight_detector',
        'minecraft:shulker_box', 'minecraft:ender_chest', 'minecraft:spawner',
    ]
    used = 0
    seen = set()
    for block in (picks if limit is None else picks[:limit]):
        cls = b.block_class.get(block)
        if not cls or cls in seen:
            continue
        source = _be_file(cls)
        if source is None:
            continue
        seen.add(cls)
        keys = extract_be_keys_inherited(source)
        scalar = [(k, v) for k, v in keys.items() if v in ('int', 'long', 'float', 'bool', 'string', 'intarray')]
        has_items = be_has_items(source)
        if not scalar and not has_items:
            continue
        # Deprioritise volatile counters that move on their own each tick.
        skip = {'Age', 'CookTime', 'CookingTotalTime', 'BurnTime', 'FuelTime', 'TicksSinceLastUse',
                'cooking_time_spent', 'cooking_total_time', 'lit_time_remaining', 'lit_total_time',
                'speed_multiplier'}
        chosen = [kv for kv in scalar if kv[0] not in skip][:2]
        plot = len(b.batch)
        x, y, z = b.pos(plot)
        cx = x + 8
        ops = [setup(f'/setblock {x} {y} {z} {block}', f'place-{cls}'),
               witness(f'/execute if block {x} {y} {z} {block}', 'identity-block')]
        merged = []
        for i, (key, kind) in enumerate(chosen):
            value = snbt_value(kind, i)
            if value is None:
                continue
            merged.append((key, value))
            ops.append(setup(f'/data merge block {x} {y} {z} {{{key}:{value}}}', f'merge-{key}'))
            ops.append(witness(f'/execute if data block {x} {y} {z} {key}', f'merged-before-{key}'))
        if has_items:
            ops.append(setup(f'/data merge block {x} {y} {z} '
                             '{Items:[{Slot:0b,id:"minecraft:coal",count:3}]}', 'merge-items'))
            ops.append(witness(f'/execute if data block {x} {y} {z} Items[0].id', 'merged-before-items'))
        ops.append(cmd(f'/clone {x} {y} {z} {x} {y} {z} {cx} {y} {z}', 'clone', expect_result=1))
        ops.append(witness(f'/execute if block {cx} {y} {z} {block}', 'clone-identity'))
        for key, _value in merged:
            ops.append(witness(f'/execute if data block {cx} {y} {z} {key}', f'clone-{key}'))
            ops.append(cmd(f'/data get block {cx} {y} {z} {key}', f'clone-{key}-value'))
        if has_items:
            ops.append(witness(f'/execute if data block {cx} {y} {z} Items[0].id', 'clone-items'))
            ops.append(cmd(f'/data get block {cx} {y} {z} Items[0].count', 'clone-items-count'))
        ops.append({'op': 'tick', 'n': tick_n, 'record': True})
        for key, _value in merged:
            ops.append(witness(f'/execute if data block {x} {y} {z} {key}', f'after-tick-{key}-kept'))
            ops.append(cmd(f'/data get block {x} {y} {z} {key}', f'after-tick-{key}'))
        if has_items and cls not in COOKERS:
            ops.append(witness(f'/execute if data block {x} {y} {z} Items[0].id', 'after-tick-items'))
            ops.append(cmd(f'/data get block {x} {y} {z} Items[0].count', 'after-tick-items-count'))
        ops.append(cmd(f'/setblock {x} {y} {z} minecraft:air', f'clear-{cls}'))
        b.add(f'block_entity:{cls}', f'{block} inherited NBT round-trip', 'block_entity', ops, cls)
        used += 1
    return used


# (entity id, class simple name, [extra NBT at summon], [extra scalar tags to read])
ENTITY_CASES = [
    ('minecraft:zombie', 'Zombie', '{IsBaby:0b}', ['IsBaby']),
    ('minecraft:drowned', 'Drowned', '{IsBaby:1b}', ['IsBaby']),
    ('minecraft:husk', 'Husk', '{IsBaby:0b}', ['IsBaby']),
    ('minecraft:wither_skeleton', 'WitherSkeleton', '{}', []),
    ('minecraft:creeper', 'Creeper', '{ExplosionRadius:5b,powered:1b}', ['ExplosionRadius', 'powered']),
    ('minecraft:enderman', 'Enderman', '{}', []),
    ('minecraft:spider', 'Spider', '{}', []),
    ('minecraft:cave_spider', 'CaveSpider', '{}', []),
    ('minecraft:silverfish', 'Silverfish', '{}', []),
    ('minecraft:endermite', 'Endermite', '{}', []),
    ('minecraft:slime', 'Slime', '{Size:2}', ['Size']),
    ('minecraft:magma_cube', 'MagmaCube', '{Size:1}', ['Size']),
    ('minecraft:ghast', 'Ghast', '{}', []),
    ('minecraft:blaze', 'Blaze', '{}', []),
    ('minecraft:vex', 'Vex', '{LifeTicks:100}', ['LifeTicks']),
    ('minecraft:pillager', 'Pillager', '{CanJoinRaid:1b}', ['CanJoinRaid']),
    ('minecraft:evoker', 'Evoker', '{}', []),
    ('minecraft:vindicator', 'Vindicator', '{}', []),
    ('minecraft:witch', 'Witch', '{}', []),
    ('minecraft:shulker', 'Shulker', '{Color:4b}', ['Color']),
    ('minecraft:phantom', 'Phantom', '{Size:2}', ['Size']),
    ('minecraft:bat', 'Bat', '{BatFlags:2}', ['BatFlags']),
    ('minecraft:pig', 'Pig', '{Saddle:1b}', ['Saddle']),
    ('minecraft:sheep', 'Sheep', '{Color:5b,Sheared:1b}', ['Color', 'Sheared']),
    ('minecraft:cow', 'Cow', '{}', []),
    ('minecraft:mooshroom', 'MushroomCow', '{Type:"brown"}', ['Type']),
    ('minecraft:chicken', 'Chicken', '{IsChickenJockey:1b}', ['IsChickenJockey']),
    ('minecraft:rabbit', 'Rabbit', '{RabbitType:2}', ['RabbitType']),
    ('minecraft:fox', 'Fox', '{Type:"snow"}', ['Type']),
    ('minecraft:ocelot', 'Ocelot', '{Trusting:1b}', ['Trusting']),
    ('minecraft:wolf', 'Wolf', '{AngerTime:20}', ['AngerTime']),
    ('minecraft:cat', 'Cat', '{CollarColor:2b}', ['CollarColor']),
    ('minecraft:horse', 'Horse', '{Tame:1b,Temper:50}', ['Tame', 'Temper']),
    ('minecraft:llama', 'Llama', '{Strength:4}', ['Strength']),
    ('minecraft:zombie_horse', 'ZombieHorse', '{Tame:1b}', ['Tame']),
    ('minecraft:polar_bear', 'PolarBear', '{}', []),
    ('minecraft:panda', 'Panda', '{MainGene:"lazy"}', ['MainGene']),
    ('minecraft:parrot', 'Parrot', '{Variant:3}', ['Variant']),
    ('minecraft:axolotl', 'Axolotl', '{Variant:2}', ['Variant']),
    ('minecraft:frog', 'Frog', '{Variant:"minecraft:cold"}', ['Variant']),
    ('minecraft:goat', 'Goat', '{IsScreamingGoat:1b}', ['IsScreamingGoat']),
    ('minecraft:armadillo', 'Armadillo', '{}', []),
    ('minecraft:bee', 'Bee', '{HasNectar:1b,CannotEnterHiveTicks:20}', ['HasNectar', 'CannotEnterHiveTicks']),
    ('minecraft:allay', 'Allay', '{DuplicationCooldown:40}', ['DuplicationCooldown']),
    ('minecraft:piglin', 'Piglin', '{IsBaby:1b,CannotHunt:1b}', ['IsBaby', 'CannotHunt']),
    ('minecraft:hoglin', 'Hoglin', '{IsImmuneToZombification:1b}', ['IsImmuneToZombification']),
    ('minecraft:zoglin', 'Zoglin', '{IsBaby:0b}', ['IsBaby']),
    ('minecraft:warden', 'Warden', '{}', []),
    ('minecraft:breeze', 'Breeze', '{}', []),
    ('minecraft:sniffer', 'Sniffer', '{}', []),
    ('minecraft:camel', 'Camel', '{}', []),
    ('minecraft:strider', 'Strider', '{Saddle:1b}', ['Saddle']),
    ('minecraft:iron_golem', 'IronGolem', '{PlayerCreated:1b}', ['PlayerCreated']),
    ('minecraft:snow_golem', 'SnowGolem', '{Pumpkin:1b}', ['Pumpkin']),
    ('minecraft:villager', 'Villager', '{VillagerData:{type:"minecraft:plains",profession:"minecraft:farmer",level:3},Xp:7}',
     ['VillagerData.level', 'Xp']),
    ('minecraft:wandering_trader', 'WanderingTrader', '{DespawnDelay:1200}', ['DespawnDelay']),
    ('minecraft:item', 'ItemEntity', '{Item:{id:"minecraft:diamond",count:3},Age:40,PickupDelay:5}',
     ['Item.count', 'Age', 'PickupDelay']),
    ('minecraft:experience_orb', 'ExperienceOrb', '{Value:17,Age:3}', ['Value', 'Age']),
    ('minecraft:armor_stand', 'ArmorStand', '{Invisible:1b,ShowArms:1b,Small:1b}', ['Invisible', 'ShowArms', 'Small']),
    ('minecraft:item_frame', 'ItemFrame', '{Item:{id:"minecraft:oak_planks",count:1},Rotation:3}',
     ['Item.count', 'Rotation']),
]

COMMON = ['NoAI', 'Silent', 'Invulnerable', 'PersistenceRequired', 'NoGravity', 'Glowing']


NON_MOB = {'ItemEntity', 'ExperienceOrb', 'ArmorStand', 'ItemFrame'}


def _summon_nbt(extra, mob=True, tags=('turbo',)):
    parts = ['Tags:[' + ','.join(f'"{tag}"' for tag in tags) + ']']
    if mob:
        parts += ['NoAI:1b', 'Silent:1b', 'Invulnerable:1b', 'PersistenceRequired:1b', 'CustomNameVisible:1b']
    else:
        parts += ['Silent:1b']
    if extra not in ('{}', ''):
        parts.append(extra[1:-1])
    return '{' + ','.join(parts) + '}'


def entity_clusters(b: Builder, limit=None):
    picks = [c for c in ENTITY_CASES if c[0] in b.entity_ids]
    if limit is not None:
        picks = picks[:limit]
    for eid, cls, extra, tags in picks:
        mob = cls not in NON_MOB
        plot = len(b.batch)
        x, y, z = b.pos(plot, dx=7, dz=7, dy=1)
        sel = b.sel(plot, eid)
        ops = [
            {'op': 'sync_randoms', 'uniquifier': 41000 + plot, 'entity_id': 4_100_000 + 1000 * plot,
             'level_seed': 9000 + plot},
            setup(f'/summon {eid} {x}.5 {y} {z}.5 {_summon_nbt(extra, mob)}', f'summon-{cls}'),
            witness(f'/execute if entity {sel}', 'identity-summon'),
            cmd(f'/execute if data entity {sel} {{Tags:["turbo"]}}', 'identity-tags', expect_result=1),
        ]
        if mob:
            for tag in ('NoAI', 'Silent', 'Invulnerable', 'PersistenceRequired'):
                ops.append(cmd(f'/execute if data entity {sel} {{{tag}:1b}}', tag.lower(), expect_result=1))
        for tag in tags:
            ops.append(cmd(f'/data get entity {sel} {tag}', tag.replace('.', '-')))
        ops.append(cmd(f'/data get entity {sel} Air', 'air-pre'))
        ops.append(cmd(f'/data get entity {sel} Fire', 'fire-pre'))
        if mob:
            ops.append(cmd(f'/data get entity {sel} Health', 'health-before'))
            ops.append(setup(f'/data merge entity {sel} {{Invulnerable:0b}}', 'vulnerable'))
            ops.append(cmd(f'/damage {sel} 2 minecraft:generic', 'damage-2', expect_result=1))
            ops.append(cmd(f'/data get entity {sel} Health', 'health-after'))
            ops.append(cmd(f'/data get entity {sel} HurtTime', 'before-hurt'))
        ops.append({'op': 'tick', 'n': 3, 'record': True})
        ops.append(cmd(f'/data get entity {sel} Air', 'air-post'))
        ops.append(cmd(f'/data get entity {sel} Fire', 'fire-post'))
        if mob:
            ops.append(cmd(f'/execute if data entity {sel} {{NoAI:1b}}', 'noai-post', expect_result=1))
            ops.append(cmd(f'/data get entity {sel} HurtTime', 'after-hurt'))
        ops.append(cmd(f'/kill {sel}', 'kill', expect_result=1))
        b.add(f'entity:{cls}', f'{eid} summon/NBT/damage/tick', 'entity', ops, cls)


def ai_tick_clusters(b: Builder):
    """Seeded AI ticks through the real tick op, then scalar/NBT state assertions."""
    cases = [
        ('minecraft:bee', 'Bee', '{HasNectar:1b}', ['HasNectar', 'CannotEnterHiveTicks']),
        ('minecraft:piglin', 'Piglin', '{IsBaby:1b}', ['IsBaby', 'CannotHunt']),
        ('minecraft:warden', 'Warden', '{}', ['anger']),
        ('minecraft:allay', 'Allay', '{DuplicationCooldown:0}', ['DuplicationCooldown']),
        ('minecraft:breeze', 'Breeze', '{}', []),
        ('minecraft:sniffer', 'Sniffer', '{}', []),
        ('minecraft:armadillo', 'Armadillo', '{}', []),
    ]
    for eid, cls, extra, tags in cases:
        plot = len(b.batch)
        x, y, z = b.pos(plot, dx=7, dz=7, dy=1)
        sel = b.sel(plot, eid)
        nbt = _summon_nbt(extra, True).replace('NoAI:1b', 'NoAI:0b')
        ops = [
            {'op': 'sync_randoms', 'uniquifier': 63000 + plot,
             'entity_id': 6_300_000 + 1000 * plot, 'level_seed': 21000 + plot},
            setup(f'/summon {eid} {x}.5 {y} {z}.5 {nbt}', f'summon-{cls}'),
            witness(f'/execute if entity {sel}', 'identity-summon'),
            cmd(f'/data get entity {sel} Health', 'health-pre'),
            cmd(f'/data get entity {sel} Air', 'air-pre'),
            cmd(f'/data get entity {sel} Fire', 'fire-pre'),
        ]
        for tag in tags:
            ops.append(cmd(f'/data get entity {sel} {tag}', tag))
        ops.append(setup(f'/data merge entity {sel} {{PortalCooldown:10}}', 'portal-cooldown'))
        ops.append(cmd(f'/data get entity {sel} PortalCooldown', 'before-portal'))
        ops.append({'op': 'tick', 'n': 20, 'record': True})
        ops.append(cmd(f'/data get entity {sel} PortalCooldown', 'after-portal'))
        ops.append(cmd(f'/data get entity {sel} Air', 'air-post'))
        ops.append(cmd(f'/data get entity {sel} Fire', 'fire-post'))
        ops.append(cmd(f'/data get entity {sel} NoAI', 'noai-post'))
        for tag in tags:
            ops.append(cmd(f'/data get entity {sel} {tag}', f'{tag}-post'))
        ops.append(cmd(f'/kill {sel}', 'kill', expect_result=1))
        b.add(f'ai_tick:{cls}', f'{eid} seeded 20-tick AI', 'ai_tick', ops, cls)


def random_tick_clusters(b: Builder):
    """The random_tick op: one fixed position, a seeded level random, one assertion per outcome."""
    cases = [
        ('minecraft:wheat', 'minecraft:farmland[moisture=7]', 'wheat', ['age=%d' % i for i in range(8)], 1),
        ('minecraft:sugar_cane', 'minecraft:sand', 'sugar-cane', ['age=%d' % i for i in range(16)], 1),
        ('minecraft:cactus', 'minecraft:sand', 'cactus', ['age=%d' % i for i in range(16)], 1),
        ('minecraft:copper_block', None, 'copper', [None, 'minecraft:exposed_copper', 'minecraft:weathered_copper', 'minecraft:oxidized_copper'], 64),
        ('minecraft:fire', None, 'fire', [None, 'minecraft:air'], 4),
    ]
    for i, (block, support, slug, outcomes, n) in enumerate(cases):
        plot = len(b.batch)
        x, y, z = b.pos(plot)
        if support:
            ops = [setup(f'/setblock {x} {y - 1} {z} {support}', f'support-{slug}')]
        else:
            ops = []
        ops.append({'op': 'sync_randoms', 'uniquifier': 52000 + plot,
                    'entity_id': 5_200_000 + 1000 * plot, 'level_seed': 12000 + plot})
        state = block if block != 'minecraft:wheat' else 'minecraft:wheat[age=0]'
        ops.append(setup(f'/setblock {x} {y} {z} {state}', f'place-{slug}'))
        ops.append(witness(f'/execute if block {x} {y} {z} {state}', f'{slug}-identity'))
        ops.append({'op': 'random_tick', 'pos': [x, y, z], 'n': n, 'record': True})
        for j, outcome in enumerate(outcomes):
            text = outcome if outcome and ':' in outcome else (f'{block}[{outcome}]' if outcome else block)
            if block == 'minecraft:fire' and outcome is None:
                continue
            ops.append(cmd(f'/execute if block {x} {y} {z} {text}', f'{slug}-outcome-{j}'))
        ops.append(cmd(f'/setblock {x} {y} {z} minecraft:air', f'clear-{slug}'))
        b.add(f'random_tick:{slug}', f'{block} seeded random tick x{n}', 'random_tick', ops, None)
    _lava_fire_cluster(b)


LAVA_FIRE_NEIGHBOURS = ((1, 0), (-1, 0), (0, 1), (0, -1), (1, 1), (1, -1), (-1, 1), (-1, -1))


def _lava_fire_labels():
    return [f'above-outcome-{j}' for j in range(len(LAVA_FIRE_NEIGHBOURS))]


def _lava_fire_cluster(b: Builder):
    """Lava's fluid tick must ignite a flammable neighbour: the RNG side effect #7963 mirrors."""
    plot = len(b.batch)
    x, y, z = b.pos(plot)
    ops = [setup('/gamerule doFireTick true', 'fire-tick'),
           setup(f'/setblock {x} {y} {z} minecraft:lava', 'place-lava')]
    for dx, dz in LAVA_FIRE_NEIGHBOURS:
        ops.append(setup(f'/setblock {x + dx} {y} {z + dz} minecraft:oak_planks', f'planks-{dx}-{dz}'))
        ops.append(setup(f'/setblock {x + dx} {y + 1} {z + dz} minecraft:air', f'air-{dx}-{dz}'))
    ops.append({'op': 'sync_randoms', 'uniquifier': 95000 + plot,
                'entity_id': 9_500_000 + 1000 * plot, 'level_seed': 71000 + plot})
    ops.append(witness(f'/execute if block {x} {y} {z} minecraft:lava', 'identity-lava'))
    ops.append({'op': 'random_tick', 'pos': [x, y, z], 'n': 96, 'record': True})
    fire_labels = _lava_fire_labels()
    for label, (dx, dz) in zip(fire_labels, LAVA_FIRE_NEIGHBOURS):
        ops.append(cmd(f'/execute if block {x + dx} {y + 1} {z + dz} minecraft:fire', label))
    ops.append(witness(f'/execute if block {x} {y} {z} minecraft:lava', 'lava-still-there'))
    ops.append(setup('/gamerule doFireTick false', 'fire-tick-restore'))
    ops.append(cmd(f'/setblock {x} {y} {z} minecraft:air', 'clear-lava'))
    b.add('random_tick:lava', 'minecraft:lava seeded fluid tick ignites a neighbour', 'random_tick',
          ops, 'LavaFluid', require_any=fire_labels)


# Scale-up batches: every case has a firing precondition and one probe per observable outcome.

def _prop_probes(b, block, prop, cap=20):
    vals = []
    for props in b.variants.get(block, []):
        value = props.get(prop)
        if value is not None and value not in vals:
            vals.append(value)
    return [f'{block}[{prop}={value}]' for value in vals[:cap]]


def _id_probes(states):
    return [s if ':' in s else 'minecraft:' + s for s in states]


# (state, support-below, extra [(dx,dy,dz,state)], probe spec, n, class); probe spec is ('prop'|'id'|'above'|'unless', ...).
RT_SCALE_CASES = [
    ('minecraft:wheat[age=0]', 'minecraft:farmland[moisture=7]', [], ('prop', 'minecraft:wheat', 'age'), 96, 'CropBlock'),
    ('minecraft:carrots[age=0]', 'minecraft:farmland[moisture=7]', [], ('prop', 'minecraft:carrots', 'age'), 96, 'CropBlock'),
    ('minecraft:potatoes[age=0]', 'minecraft:farmland[moisture=7]', [], ('prop', 'minecraft:potatoes', 'age'), 96, 'CropBlock'),
    ('minecraft:beetroots[age=0]', 'minecraft:farmland[moisture=7]', [], ('prop', 'minecraft:beetroots', 'age'), 96, 'BeetrootBlock'),
    ('minecraft:torchflower_crop[age=0]', 'minecraft:farmland[moisture=7]', [], [('prop', 'minecraft:torchflower_crop', 'age'),
                                                                              ('id', ['minecraft:air']),
                                                                              ('unless', 'minecraft:torchflower_crop[age=0]')], 96, 'TorchflowerCropBlock'),
    ('minecraft:sugar_cane[age=0]', 'minecraft:sand', [], [('prop', 'minecraft:sugar_cane', 'age'),
                                                          ('above', 'prop', 'minecraft:sugar_cane', 'age'),
                                                          ('above', 'id', ['minecraft:sugar_cane', 'minecraft:air'])], 96, 'SugarCaneBlock'),
    ('minecraft:cactus[age=0]', 'minecraft:sand', [], [('prop', 'minecraft:cactus', 'age'),
                                                       ('above', 'prop', 'minecraft:cactus', 'age'),
                                                       ('above', 'id', ['minecraft:cactus', 'minecraft:air'])], 96, 'CactusBlock'),
    ('minecraft:bamboo[age=0]', 'minecraft:dirt', [], [('prop', 'minecraft:bamboo', 'age'),
                                                       ('above', 'prop', 'minecraft:bamboo', 'age'),
                                                       ('above', 'id', ['minecraft:bamboo', 'minecraft:air'])], 96, 'BambooStalkBlock'),
    ('minecraft:bamboo_sapling', 'minecraft:dirt', [], ('id', ['minecraft:bamboo_sapling', 'minecraft:bamboo']), 96, 'BambooSaplingBlock'),
    ('minecraft:kelp[age=0]', 'minecraft:water', [(0, 1, 0, 'minecraft:water')], [('prop', 'minecraft:kelp', 'age'),
                                                                              ('above', 'prop', 'minecraft:kelp_plant', 'age'),
                                                                              ('above', 'id', ['minecraft:kelp_plant', 'minecraft:kelp', 'minecraft:water'])], 96, 'GrowingPlantHeadBlock'),
    ('minecraft:sweet_berry_bush[age=0]', 'minecraft:dirt', [], ('prop', 'minecraft:sweet_berry_bush', 'age'), 96, 'SweetBerryBushBlock'),
    ('minecraft:nether_wart[age=0]', 'minecraft:soul_sand', [], ('prop', 'minecraft:nether_wart', 'age'), 96, 'NetherWartBlock'),
    ('minecraft:cocoa[age=0,facing=north]', None, [(0, 0, -1, 'minecraft:jungle_log')], ('prop', 'minecraft:cocoa', 'age'), 96, 'CocoaBlock'),
    ('minecraft:chorus_flower[age=0]', 'minecraft:end_stone', [], [('prop', 'minecraft:chorus_flower', 'age'),
                                                                   ('id', ['minecraft:air', 'minecraft:chorus_plant']),
                                                                   ('unless', 'minecraft:chorus_flower[age=0]')], 96, 'ChorusFlowerBlock'),
    ('minecraft:pumpkin_stem[age=0]', 'minecraft:farmland[moisture=7]', [], ('prop', 'minecraft:pumpkin_stem', 'age'), 96, 'StemBlock'),
    ('minecraft:melon_stem[age=0]', 'minecraft:farmland[moisture=7]', [], ('prop', 'minecraft:melon_stem', 'age'), 96, 'StemBlock'),
    ('minecraft:farmland[moisture=7]', None, [], ('id', ['minecraft:farmland', 'minecraft:dirt']), 96, 'FarmlandBlock'),
    ('minecraft:grass_block[snowy=false]', 'minecraft:dirt', [], [('id', ['minecraft:grass_block', 'minecraft:dirt']),
                                                                  ('prop', 'minecraft:grass_block', 'snowy')], 96, 'GrassBlock'),
    ('minecraft:mycelium[snowy=false]', 'minecraft:dirt', [], [('id', ['minecraft:mycelium', 'minecraft:dirt']),
                                                              ('prop', 'minecraft:mycelium', 'snowy')], 96, 'SpreadingSnowyBlock'),
    ('minecraft:crimson_nylium', 'minecraft:netherrack', [], ('id', ['minecraft:crimson_nylium', 'minecraft:netherrack']), 96, 'NyliumBlock'),
    ('minecraft:warped_nylium', 'minecraft:netherrack', [], ('id', ['minecraft:warped_nylium', 'minecraft:netherrack']), 96, 'NyliumBlock'),
    ('minecraft:ice', None, [], ('id', ['minecraft:ice', 'minecraft:water']), 160, 'IceBlock'),
    ('minecraft:frosted_ice[age=0]', None, [], [('id', ['minecraft:frosted_ice', 'minecraft:water']),
                                                ('prop', 'minecraft:frosted_ice', 'age')], 160, 'FrostedIceBlock'),
    ('minecraft:snow[layers=1]', None, [], [('id', ['minecraft:snow', 'minecraft:air']),
                                            ('prop', 'minecraft:snow', 'layers')], 160, 'SnowLayerBlock'),
    ('minecraft:vine[up=false,north=true]', None, [(0, 0, -1, 'minecraft:stone')], [('id', ['minecraft:vine', 'minecraft:air']),
                                                                                   ('prop', 'minecraft:vine', 'north'),
                                                                                   ('prop', 'minecraft:vine', 'up')], 96, 'VineBlock'),
    ('minecraft:glow_lichen[up=false,north=true]', None, [(0, 0, -1, 'minecraft:stone')], [('id', ['minecraft:glow_lichen', 'minecraft:air']),
                                                                                           ('prop', 'minecraft:glow_lichen', 'north')], 96, 'GlowLichenBlock'),
    ('minecraft:pale_hanging_moss[tip=true]', None, [(0, 1, 0, 'minecraft:pale_hanging_moss[tip=false]')], [('id', ['minecraft:pale_hanging_moss', 'minecraft:air']),
                                                                                                             ('prop', 'minecraft:pale_hanging_moss', 'tip')], 96, 'HangingMossBlock'),
    ('minecraft:pale_moss_carpet[bottom=true]', 'minecraft:pale_moss_block', [], [('id', ['minecraft:pale_moss_carpet', 'minecraft:air']),
                                                                                  ('prop', 'minecraft:pale_moss_carpet', 'bottom')], 96, 'MossyCarpetBlock'),
    ('minecraft:pointed_dripstone[thickness=tip,vertical_direction=down,waterlogged=false]', None, [], ('prop', 'minecraft:pointed_dripstone', 'thickness'), 96, 'PointedDripstoneBlock'),
    ('minecraft:big_dripleaf[tilt=none,facing=north,waterlogged=false]', 'minecraft:clay', [], ('prop', 'minecraft:big_dripleaf', 'tilt'), 96, 'BigDripleafBlock'),
    ('minecraft:small_dripleaf[half=lower,facing=north,waterlogged=false]', 'minecraft:clay', [], [('id', ['minecraft:small_dripleaf', 'minecraft:big_dripleaf']),
                                                                                                   ('prop', 'minecraft:small_dripleaf', 'half')], 96, 'SmallDripleafBlock'),
    ('minecraft:sea_pickle[pickles=1,waterlogged=true]', 'minecraft:sand', [(0, 1, 0, 'minecraft:water')], ('prop', 'minecraft:sea_pickle', 'pickles'), 96, 'SeaPickleBlock'),
    ('minecraft:turtle_egg[eggs=1,hatch=0]', 'minecraft:sand', [], [('id', ['minecraft:turtle_egg', 'minecraft:air']),
                                                                    ('prop', 'minecraft:turtle_egg', 'hatch'),
                                                                    ('prop', 'minecraft:turtle_egg', 'eggs')], 200, 'TurtleEggBlock'),
    ('minecraft:sniffer_egg[hatch=0]', 'minecraft:sand', [], [('id', ['minecraft:sniffer_egg', 'minecraft:air']),
                                                              ('prop', 'minecraft:sniffer_egg', 'hatch')], 200, 'SnifferEggBlock'),
    ('minecraft:budding_amethyst', None, [], ('above', 'id', ['minecraft:air', 'minecraft:small_amethyst_bud',
                                                              'minecraft:medium_amethyst_bud',
                                                              'minecraft:large_amethyst_bud',
                                                              'minecraft:amethyst_cluster']), 128, 'BuddingAmethystBlock'),
    ('minecraft:redstone_ore[lit=true]', None, [], ('prop', 'minecraft:redstone_ore', 'lit'), 16, 'RedStoneOreBlock'),
    ('minecraft:redstone_lamp[lit=true]', None, [], ('prop', 'minecraft:redstone_lamp', 'lit'), 16, 'RedstoneLampBlock'),
    ('minecraft:oak_leaves[distance=7,persistent=false,waterlogged=false]', None, [], ('id', ['minecraft:oak_leaves', 'minecraft:air']), 160, 'LeavesBlock'),
    ('minecraft:tube_coral_block', 'minecraft:water', [], ('id', ['minecraft:tube_coral_block', 'minecraft:dead_tube_coral_block']), 96, 'CoralBlock'),
    ('minecraft:tube_coral[waterlogged=false]', 'minecraft:water', [(0, 1, 0, 'minecraft:water')], [('id', ['minecraft:tube_coral', 'minecraft:dead_tube_coral']),
                                                                                                     ('prop', 'minecraft:tube_coral', 'waterlogged')], 96, 'CoralPlantBlock'),
    ('minecraft:tube_coral_fan[waterlogged=false]', 'minecraft:water', [(0, 1, 0, 'minecraft:water')], [('id', ['minecraft:tube_coral_fan', 'minecraft:dead_tube_coral_fan']),
                                                                                                         ('prop', 'minecraft:tube_coral_fan', 'waterlogged')], 96, 'CoralFanBlock'),
    ('minecraft:seagrass', 'minecraft:sand', [], ('id', ['minecraft:seagrass', 'minecraft:air']), 96, 'SeagrassBlock'),
    ('minecraft:mangrove_propagule[age=0,hanging=false,stage=0,waterlogged=false]', 'minecraft:dirt', [], [('prop', 'minecraft:mangrove_propagule', 'age'),
                                                                                                           ('id', ['minecraft:air']),
                                                                                                           ('unless', 'minecraft:mangrove_propagule[age=0,hanging=false,stage=0,waterlogged=false]')], 160, 'MangrovePropaguleBlock'),
    ('minecraft:oak_sapling[stage=0]', 'minecraft:dirt', [], ('id', ['minecraft:oak_sapling', 'minecraft:oak_log', 'minecraft:air']), 200, 'SaplingBlock'),
    ('minecraft:azalea', 'minecraft:dirt', [], ('id', ['minecraft:azalea', 'minecraft:oak_log']), 200, 'AzaleaBlock'),
    ('minecraft:short_grass', 'minecraft:dirt', [], ('id', ['minecraft:short_grass', 'minecraft:air']), 96, 'TallGrassBlock'),
    ('minecraft:closed_eyeblossom', 'minecraft:dirt', [], ('id', ['minecraft:closed_eyeblossom', 'minecraft:open_eyeblossom']), 96, 'EyeblossomBlock'),
    ('minecraft:sculk_catalyst', 'minecraft:sculk', [], ('id', ['minecraft:sculk_catalyst', 'minecraft:sculk']), 64, 'SculkCatalystBlock'),
    ('minecraft:sculk_shrieker[can_summon=true,shrieking=false,waterlogged=false]', 'minecraft:sculk', [], [('id', ['minecraft:sculk_shrieker', 'minecraft:sculk']),
                                                                                                           ('prop', 'minecraft:sculk_shrieker', 'shrieking')], 16, 'SculkShriekerBlock'),
]

# Transitions a seeded fixture must show in vanilla: frost/snow/ice/redstone/farmland are deterministic.
REQUIRED_TRANSITIONS = {
    'minecraft:ice': {'minecraft:water'},
    'minecraft:frosted_ice': {'minecraft:water'},
    'minecraft:snow': {'minecraft:air'},
    'minecraft:farmland': {'minecraft:dirt'},
    'minecraft:redstone_ore': {'minecraft:redstone_ore[lit=false]'},
    'minecraft:redstone_lamp': {'minecraft:redstone_lamp[lit=false]'},
}


def _run_probes(ops, x, y, z, probes, where='self'):
    """Emit one recorded outcome probe per candidate state (labels share the runtime detector's form)."""
    px, py, pz = (x, y + 1, z) if where == 'above' else (x, y, z)
    labels = []
    for j, state in enumerate(probes):
        label = f'{where}-outcome-{j}'
        labels.append((label, state))
        ops.append(cmd(f'/execute if block {px} {py} {pz} {state}', label))
    return labels


def _require_transitions(base_block, labels):
    """Labels whose state proves the intended, deterministic vanilla transition, if any."""
    required = REQUIRED_TRANSITIONS.get(base_block, set())
    return [label for label, state in labels if state in required]


def random_tick_scale_clusters(b: Builder, limit=None):
    cases = list(RT_SCALE_CASES)
    if limit is not None:
        cases = cases[:limit]
    for state, support, extra, spec, n, cls in cases:
        block = state.split('[', 1)[0]
        plot = len(b.batch)
        x, y, z = b.pos(plot)
        ops = []
        if support:
            ops.append(setup(f'/setblock {x} {y - 1} {z} {support}', f'support-{cls}'))
        for dx, dy, dz, extra_state in extra:
            ops.append(setup(f'/setblock {x + dx} {y + dy} {z + dz} {extra_state}', f'extra-{cls}'))
        ops.append({'op': 'sync_randoms', 'uniquifier': 71000 + plot,
                    'entity_id': 7_100_000 + 1000 * plot, 'level_seed': 31000 + plot})
        ops.append(setup(f'/setblock {x} {y} {z} {state}', f'place-{cls}'))
        ops.append(witness(f'/execute if block {x} {y} {z} {state}', f'{cls}-identity'))
        ops.append({'op': 'random_tick', 'pos': [x, y, z], 'n': n, 'record': True})
        specs = spec if isinstance(spec, list) else [spec]
        labels = []
        for one in specs:
            kind = one[0]
            if kind == 'prop':
                labels += _run_probes(ops, x, y, z, _prop_probes(b, one[1], one[2]))
            elif kind == 'id':
                labels += _run_probes(ops, x, y, z, _id_probes(one[1]))
            elif kind == 'above':
                if one[1] == 'prop':
                    probes = _prop_probes(b, one[2], one[3])
                else:
                    probes = _id_probes(one[2])
                labels += _run_probes(ops, x, y, z, probes, where='above')
            elif kind == 'unless':
                ops.append(witness(f'/execute unless block {x} {y} {z} {one[1]}', f'absent-outcome-{len(ops)}'))
            elif kind == 'unless-above':
                ops.append(witness(f'/execute unless block {x} {y + 1} {z} {one[1]}', f'above-absent-outcome-{len(ops)}'))
        ops.append(cmd(f'/setblock {x} {y} {z} minecraft:air', f'clear-{cls}'))
        require_any = _require_transitions(block, labels)
        b.add(f'random_tick:{cls}:{state.split("[")[0].split(":")[1]}',
              f'{block} seeded random tick x{n} ({cls})', 'random_tick', ops, cls,
              require_any=require_any)


AI_SCALE_CASES = [
    # (entity, class, extra NBT, scalar tags, brain/memory paths)
    ('minecraft:allay', 'Allay', '{DuplicationCooldown:0}', ['DuplicationCooldown'], []),
    ('minecraft:armadillo', 'Armadillo', '{}', ['Age', 'Invulnerable'], []),
    ('minecraft:axolotl', 'Axolotl', '{Variant:2}', ['Variant'], []),
    ('minecraft:bat', 'Bat', '{BatFlags:0}', ['BatFlags'], []),
    ('minecraft:bee', 'Bee', '{HasNectar:1b,CannotEnterHiveTicks:20}', ['HasNectar', 'CannotEnterHiveTicks'], []),
    ('minecraft:blaze', 'Blaze', '{}', ['Fire', 'Air'], []),
    ('minecraft:bogged', 'Bogged', '{}', ['Sheared', 'Air'], []),
    ('minecraft:breeze', 'Breeze', '{}', ['Health', 'Air'], []),
    ('minecraft:camel', 'Camel', '{Tame:1b}', ['Tame', 'Sitting'], []),
    ('minecraft:cat', 'Cat', '{CollarColor:2b,Variant:"minecraft:tabby"}', ['CollarColor'], []),
    ('minecraft:cave_spider', 'CaveSpider', '{}', ['Health'], []),
    ('minecraft:chicken', 'Chicken', '{IsChickenJockey:0b}', ['IsChickenJockey'], []),
    ('minecraft:cod', 'Cod', '{}', ['FromBucket', 'Air'], []),
    ('minecraft:cow', 'Cow', '{}', ['Health'], []),
    ('minecraft:creeper', 'Creeper', '{ExplosionRadius:3b}', ['ExplosionRadius', 'powered'], []),
    ('minecraft:dolphin', 'Dolphin', '{}', ['Air'], []),
    ('minecraft:donkey', 'Donkey', '{Tame:1b,Temper:30}', ['Tame', 'Temper'], []),
    ('minecraft:drowned', 'Drowned', '{IsBaby:0b}', ['IsBaby'], []),
    ('minecraft:elder_guardian', 'ElderGuardian', '{}', ['Health'], []),
    ('minecraft:enderman', 'Enderman', '{}', ['Health'], []),
    ('minecraft:evoker', 'Evoker', '{}', ['CanJoinRaid'], []),
    ('minecraft:fox', 'Fox', '{Type:"snow",Sitting:1b}', ['Type', 'Sitting'], []),
    ('minecraft:frog', 'Frog', '{Variant:"minecraft:temperate"}', [], []),
    ('minecraft:ghast', 'Ghast', '{}', ['Health'], []),
    ('minecraft:glow_squid', 'GlowSquid', '{}', ['Air'], []),
    ('minecraft:goat', 'Goat', '{IsScreamingGoat:0b}', ['IsScreamingGoat'], []),
    ('minecraft:guardian', 'Guardian', '{}', ['Health'], []),
    ('minecraft:happy_ghast', 'HappyGhast', '{}', ['Health'], []),
    ('minecraft:hoglin', 'Hoglin', '{IsImmuneToZombification:1b}', ['IsImmuneToZombification'], []),
    ('minecraft:horse', 'Horse', '{Tame:1b,Temper:50}', ['Tame', 'Temper'], []),
    ('minecraft:husk', 'Husk', '{IsBaby:0b}', ['IsBaby'], []),
    ('minecraft:illusioner', 'Illusioner', '{}', ['CanJoinRaid'], []),
    ('minecraft:iron_golem', 'IronGolem', '{PlayerCreated:0b}', ['PlayerCreated'], []),
    ('minecraft:llama', 'Llama', '{Strength:3}', ['Strength'], []),
    ('minecraft:magma_cube', 'MagmaCube', '{Size:1}', ['Size'], []),
    ('minecraft:mooshroom', 'MushroomCow', '{Type:"red"}', ['Type'], []),
    ('minecraft:mule', 'Mule', '{Tame:1b,Temper:20}', ['Tame', 'Temper'], []),
    ('minecraft:ocelot', 'Ocelot', '{Trusting:0b}', ['Trusting'], []),
    ('minecraft:panda', 'Panda', '{MainGene:"lazy"}', ['MainGene'], []),
    ('minecraft:parrot', 'Parrot', '{Variant:0}', ['Variant'], []),
    ('minecraft:phantom', 'Phantom', '{}', [], []),
    ('minecraft:piglin', 'Piglin', '{IsBaby:0b,CannotHunt:1b}', ['IsBaby', 'CannotHunt'], []),
    ('minecraft:piglin_brute', 'PiglinBrute', '{}', ['Health'], []),
    ('minecraft:pillager', 'Pillager', '{CanJoinRaid:1b}', ['CanJoinRaid'], []),
    ('minecraft:polar_bear', 'PolarBear', '{}', ['Health'], []),
    ('minecraft:pufferfish', 'Pufferfish', '{}', ['PuffState', 'Air'], []),
    ('minecraft:rabbit', 'Rabbit', '{RabbitType:2}', ['RabbitType'], []),
    ('minecraft:ravager', 'Ravager', '{}', ['Health'], []),
    ('minecraft:salmon', 'Salmon', '{}', ['FromBucket', 'Air'], []),
    ('minecraft:sheep', 'Sheep', '{Color:3b,Sheared:0b}', ['Color', 'Sheared'], []),
    ('minecraft:shulker', 'Shulker', '{Color:4b}', ['Color'], []),
    ('minecraft:silverfish', 'Silverfish', '{}', ['Health'], []),
    ('minecraft:skeleton', 'Skeleton', '{}', ['Health'], []),
    ('minecraft:skeleton_horse', 'SkeletonHorse', '{Tame:1b}', ['Tame'], []),
    ('minecraft:slime', 'Slime', '{Size:2}', ['Size'], []),
    ('minecraft:sniffer', 'Sniffer', '{}', ['Health'], []),
    ('minecraft:snow_golem', 'SnowGolem', '{Pumpkin:1b}', ['Pumpkin'], []),
    ('minecraft:spider', 'Spider', '{}', ['Health'], []),
    ('minecraft:squid', 'Squid', '{}', ['Air'], []),
    ('minecraft:stray', 'Stray', '{}', ['Health'], []),
    ('minecraft:strider', 'Strider', '{Saddle:0b}', [], []),
    ('minecraft:tadpole', 'Tadpole', '{}', ['Age', 'Air'], []),
    ('minecraft:trader_llama', 'TraderLlama', '{Strength:2}', ['Strength'], []),
    ('minecraft:tropical_fish', 'TropicalFish', '{Variant:"flopper"}', ['Variant'], []),
    ('minecraft:turtle', 'Turtle', '{}', ['Age', 'Air'], []),
    ('minecraft:vex', 'Vex', '{}', [], []),
    ('minecraft:villager', 'Villager',
     '{VillagerData:{type:"minecraft:plains",profession:"minecraft:farmer",level:3},Xp:7}',
     ['VillagerData.level', 'Xp'], ['Brain.memories."minecraft:home"']),
    ('minecraft:vindicator', 'Vindicator', '{CanJoinRaid:1b}', ['CanJoinRaid'], []),
    ('minecraft:wandering_trader', 'WanderingTrader', '{DespawnDelay:1200}', ['DespawnDelay'], []),
    ('minecraft:warden', 'Warden', '{}', ['anger'], ['Brain.memories."minecraft:anger_level"']),
    ('minecraft:witch', 'Witch', '{}', ['Health'], []),
    ('minecraft:wither', 'WitherBoss', '{}', ['Health', 'Invul'], []),
    ('minecraft:wither_skeleton', 'WitherSkeleton', '{}', ['Health'], []),
    ('minecraft:wolf', 'Wolf', '{CollarColor:1b}', ['CollarColor'], []),
    ('minecraft:zoglin', 'Zoglin', '{IsBaby:0b}', ['IsBaby'], []),
    ('minecraft:zombie', 'Zombie', '{IsBaby:0b}', ['IsBaby'], []),
    ('minecraft:zombie_villager', 'ZombieVillager',
     '{VillagerData:{type:"minecraft:plains",profession:"minecraft:farmer",level:1}}',
     ['VillagerData.level'], []),
    ('minecraft:zombified_piglin', 'ZombifiedPiglin', '{AngerTime:0}', [], []),
]


def _brain_slug(path):
    return path.rsplit('.', 1)[-1].replace('"', '').replace(':', '-').replace('.', '-')


def ai_tick_scale_clusters(b: Builder, limit=None):
    cases = [c for c in AI_SCALE_CASES if c[0] in b.entity_ids]
    if limit is not None:
        cases = cases[:limit]
    for eid, cls, extra, tags, brains in cases:
        plot = len(b.batch)
        x, y, z = b.pos(plot, dx=7, dz=7, dy=1)
        sel = b.sel(plot, eid)
        nbt = _summon_nbt(extra, True).replace('NoAI:1b', 'NoAI:0b').replace(
            'CustomNameVisible:1b', 'CustomNameVisible:1b,NoGravity:1b')
        ops = [
            {'op': 'sync_randoms', 'uniquifier': 83000 + plot,
             'entity_id': 8_300_000 + 1000 * plot, 'level_seed': 41000 + plot},
            setup(f'/summon {eid} {x}.5 {y} {z}.5 {nbt}', f'summon-{cls}'),
            witness(f'/execute if entity {sel}', 'identity-summon'),
            cmd(f'/data get entity {sel} Health', 'health-pre'),
            cmd(f'/data get entity {sel} Air', 'air-pre'),
            cmd(f'/data get entity {sel} Fire', 'fire-pre'),
        ]
        for tag in tags:
            ops.append(cmd(f'/data get entity {sel} {tag}', tag.replace('.', '-')))
        for brain in brains:
            slug = _brain_slug(brain)
            ops.append(cmd(f'/data get entity {sel} {brain}', f'brain-{slug}-pre'))
        # Non-lethal tick stimulus: baseTick decrements the portal cooldown for every entity.
        ops.append(setup(f'/data merge entity {sel} {{PortalCooldown:10}}', 'portal-cooldown'))
        ops.append(cmd(f'/data get entity {sel} PortalCooldown', 'before-portal'))
        ops.append({'op': 'tick', 'n': 20, 'record': True})
        ops.append(cmd(f'/data get entity {sel} PortalCooldown', 'after-portal'))
        ops.append(cmd(f'/data get entity {sel} Health', 'health-post'))
        ops.append(cmd(f'/data get entity {sel} Air', 'air-post'))
        ops.append(cmd(f'/data get entity {sel} Fire', 'fire-post'))
        ops.append(cmd(f'/execute if data entity {sel} {{Invulnerable:1b}}', 'invulnerable-post',
                       expect_result=1))
        for tag in tags:
            ops.append(cmd(f'/data get entity {sel} {tag}', f'{tag.replace(".", "-")}-post'))
        for brain in brains:
            slug = _brain_slug(brain)
            ops.append(cmd(f'/data get entity {sel} {brain}', f'brain-{slug}-post'))
        ops.append(cmd(f'/kill {sel}', 'kill', expect_result=1))
        b.add(f'ai_tick:{cls}', f'{eid} seeded 20-tick AI tick', 'ai_tick', ops, cls)


RT_REST_CASES = [
    # (block, class, support-below, extra [(dx,dy,dz,state)], property, n)
    ('minecraft:stone_pressure_plate', 'BasePressurePlateBlock', 'minecraft:stone', [], 'powered', 96),
    ('minecraft:big_dripleaf_stem', 'BigDripleafStemBlock', 'minecraft:clay', [], 'facing', 96),
    ('minecraft:suspicious_sand', 'BrushableBlock', 'minecraft:sand', [], 'dusted', 96),
    ('minecraft:bubble_column', 'BubbleColumnBlock', 'minecraft:magma_block', [(0, 1, 0, 'minecraft:water')], 'drag', 96),
    ('minecraft:stone_button', 'ButtonBlock', 'minecraft:stone', [], 'powered', 96),
    ('minecraft:cave_vines[age=0,berries=false]', 'CaveVinesBlock', None, [(0, 1, 0, 'minecraft:stone')], 'berries', 160),
    ('minecraft:cave_vines_plant[berries=false]', 'CaveVinesPlantBlock', None, [(0, 1, 0, 'minecraft:cave_vines[age=0,berries=false]')], 'berries', 160),
    ('minecraft:chest', 'ChestBlock', None, [], 'facing', 96),
    ('minecraft:chorus_plant', 'ChorusPlantBlock', 'minecraft:end_stone', [], 'north', 96),
    ('minecraft:command_block[facing=north,conditional=false]', 'CommandBlock', None, [], 'conditional', 96),
    ('minecraft:comparator[facing=north]', 'ComparatorBlock', None, [], 'powered', 96),
    ('minecraft:composter', 'ComposterBlock', None, [], 'level', 160),
    ('minecraft:crafter[facing=north,crafting=false,triggered=false]', 'CrafterBlock', None, [], 'crafting', 96),
    ('minecraft:creaking_heart[axis=y,active=false]', 'CreakingHeartBlock', 'minecraft:pale_oak_log', [], 'active', 96),
    ('minecraft:detector_rail', 'DetectorRailBlock', None, [], 'powered', 96),
    ('minecraft:repeater[facing=north]', 'DiodeBlock', None, [], 'powered', 96),
    ('minecraft:dispenser[facing=north,triggered=false]', 'DispenserBlock', None, [], 'triggered', 96),
    ('minecraft:dried_ghast[facing=north,waterlogged=false]', 'DriedGhastBlock', None, [], 'facing', 96),
    ('minecraft:ender_chest[facing=north,waterlogged=false]', 'EnderChestBlock', None, [], 'waterlogged', 96),
    ('minecraft:sand', 'FallingBlock', None, [], None, 96),
    ('minecraft:firefly_bush', 'FireflyBushBlock', 'minecraft:dirt', [], None, 96),
    ('minecraft:wildflowers[facing=north,flower_amount=1]', 'FlowerBedBlock', 'minecraft:dirt', [], 'flower_amount', 96),
    ('minecraft:potted_oak_sapling', 'FlowerPotBlock', None, [], None, 96),
    ('minecraft:twisting_vines_plant', 'GrowingPlantBodyBlock', None, [(0, 1, 0, 'minecraft:twisting_vines[age=0]')], 'age', 160),
    ('minecraft:twisting_vines[age=0]', 'GrowingPlantBlock', 'minecraft:netherrack', [], 'age', 160),
    ('minecraft:kelp[age=0]', 'KelpBlock', 'minecraft:water', [(0, 1, 0, 'minecraft:water')], 'age', 160),
    ('minecraft:lectern[facing=north,has_book=false,powered=false]', 'LecternBlock', None, [], 'has_book', 96),
    ('minecraft:lightning_rod[facing=up,powered=false,waterlogged=false]', 'LightningRodBlock', None, [], 'powered', 96),
    ('minecraft:water[level=0]', 'LiquidBlock', None, [], 'level', 96),
    ('minecraft:brown_mushroom_block[down=true,east=true,north=true,south=true,up=true,west=true]', 'MushroomBlock', None, [], 'down', 96),
    ('minecraft:crimson_fungus', 'NetherFungusBlock', 'minecraft:crimson_nylium', [], None, 96),
    ('minecraft:nether_portal[axis=x]', 'NetherPortalBlock', None, [], 'axis', 96),
    ('minecraft:weeping_vines[age=0]', 'NetherVines', None, [(0, 1, 0, 'minecraft:netherrack')], 'age', 160),
    ('minecraft:netherrack', 'NetherrackBlock', None, [], None, 96),
    ('minecraft:observer[facing=north,powered=false]', 'ObserverBlock', None, [], 'powered', 96),
    ('minecraft:dirt_path', 'PathBlock', 'minecraft:dirt', [], None, 96),
    ('minecraft:pitcher_crop[age=0,half=lower]', 'PitcherCropBlock', 'minecraft:farmland[moisture=7]', [], 'age', 160),
    ('minecraft:redstone_torch[lit=true]', 'RedstoneTorchBlock', None, [], 'lit', 96),
    ('minecraft:rooted_dirt', 'RootedDirtBlock', None, [], None, 96),
    ('minecraft:scaffolding[bottom=false,distance=7,waterlogged=false]', 'ScaffoldingBlock', None, [], 'distance', 96),
    ('minecraft:brown_mushroom', 'ShelfMushroomBlock', 'minecraft:dirt', [], None, 96),
    ('minecraft:short_dry_grass', 'ShortDryGrassBlock', 'minecraft:sand', [], None, 96),
    ('minecraft:tall_dry_grass[half=lower]', 'TallDryGrassBlock', 'minecraft:sand', [], 'half', 96),
    ('minecraft:target', 'TargetBlock', None, [], 'power', 96),
    ('minecraft:test_block[mode=start]', 'TestBlock', None, [], 'mode', 96),
    ('minecraft:tripwire[attached=false,disarmed=false,east=false,north=false,powered=false,south=false,west=false]', 'TripWireBlock', None, [], 'powered', 96),
    ('minecraft:tripwire_hook[attached=false,facing=north,powered=false]', 'TripWireHookBlock', None, [], 'powered', 96),
    ('minecraft:copper_chest[facing=north,type=single,waterlogged=false]', 'WeatheringCopperChestBlock', None, [], 'type', 96),
    ('minecraft:copper_door[facing=north,half=lower,hinge=left,open=false,powered=false]', 'WeatheringCopperDoorBlock', None, [], 'open', 96),
    ('minecraft:water_cauldron[level=1]', 'LayeredCauldronBlock', None, [], 'level', 96),
    ('minecraft:powder_snow_cauldron[level=1]', 'LayeredCauldronBlock', None, [], 'level', 96),
    ('minecraft:campfire[lit=true,facing=north,signal_fire=false,waterlogged=false]', 'CampfireBlock', None, [], 'lit', 96),
    ('minecraft:sculk_sensor[power=0,sculk_sensor_phase=inactive,waterlogged=false]', 'SculkSensorBlock', None, [], 'power', 96),
    ('minecraft:calibrated_sculk_sensor[power=0,sculk_sensor_phase=inactive,waterlogged=false]', 'CalibratedSculkSensorBlock', None, [], 'power', 96),
]


def random_tick_rest_clusters(b: Builder):
    """Remaining random-tick pool: property-level probes for every outcome."""
    used = {c['id'] for c in b.batch}
    for block, cls, support, extra, prop, n in RT_REST_CASES:
        base_block = block.split('[', 1)[0]
        variants = b.variants.get(base_block, [])
        if '[' in block:
            state = block
        elif prop is not None:
            state_variants = [p for p in variants if prop in p]
            if not state_variants:
                continue
            state = base_block + b.variant_text(state_variants[0])
        else:
            state = base_block
        plot = len(b.batch)
        x, y, z = b.pos(plot)
        ops = []
        if support:
            ops.append(setup(f'/setblock {x} {y - 1} {z} {support}', f'support-{cls}'))
        for dx, dy, dz, extra_state in extra:
            ops.append(setup(f'/setblock {x + dx} {y + dy} {z + dz} {extra_state}', f'extra-{cls}'))
        ops.append({'op': 'sync_randoms', 'uniquifier': 91000 + plot,
                    'entity_id': 9_100_000 + 1000 * plot, 'level_seed': 51000 + plot})
        ops.append(setup(f'/setblock {x} {y} {z} {state}', f'place-{cls}'))
        ops.append(witness(f'/execute if block {x} {y} {z} {state}', f'{cls}-identity'))
        ops.append({'op': 'random_tick', 'pos': [x, y, z], 'n': n, 'record': True})
        if prop is not None:
            probes = _prop_probes(b, base_block, prop)
        else:
            probes = _id_probes([base_block, 'minecraft:air'])
        if not probes:
            probes = _id_probes([base_block, 'minecraft:air'])
        labels = _run_probes(ops, x, y, z, probes)
        ops.append(witness(f'/execute if block {x} {y} {z} {base_block}', f'{cls}-kept'))
        ops.append(cmd(f'/setblock {x} {y} {z} minecraft:air', f'clear-{cls}'))
        cid = f'random_tick_rest:{cls}:{base_block.split(":")[1]}'
        if cid in used:
            continue
        b.add(cid, f'{block} seeded random tick x{n} ({cls})', 'random_tick', ops, cls,
              require_any=_require_transitions(base_block, labels))


BLOCKS_SCALE_2_FAMILIES = [
    ('StairBlock', 14), ('SlabBlock', 14), ('WallBlock', 10), ('FenceBlock', 9),
    ('FenceGateBlock', 9), ('DoorBlock', 8), ('TrapDoorBlock', 8), ('ButtonBlock', 8),
    ('PressurePlateBlock', 8),
]

BLOCKS_SCALE_3_FAMILIES = [
    ('RedstoneTorchBlock', 1), ('RepeaterBlock', 1), ('ComparatorBlock', 1),
    ('ObserverBlock', 1), ('PistonBaseBlock', 2), ('RailBlock', 1),
    ('PoweredRailBlock', 2), ('DetectorRailBlock', 1), ('CandleBlock', 10),
    ('BedBlock', 8), ('BannerBlock', 8), ('WallBannerBlock', 8), ('SculkSensorBlock', 1),
    ('AmethystClusterBlock', 4), ('LayeredCauldronBlock', 2), ('ShelfBlock', 8),
    ('LanternBlock', 6), ('ChainBlock', 5), ('SkullBlock', 5), ('WallSkullBlock', 4),
    ('ChestBlock', 1), ('BarrelBlock', 1),
]

BLOCK_UPDATE_FAMILIES = [
    ('WallBlock', 6), ('FenceBlock', 6), ('IronBarsBlock', 4),
    ('StainedGlassPaneBlock', 4), ('WeatheringCopperBarsBlock', 2),
]


def _family_blocks(b: Builder, families, width):
    """Deterministic per-family picks that have at least two property variants."""
    picks = []
    for cls, count in families:
        names = [n for n in sorted(b.block_class)
                 if b.block_class[n] == cls and len(b.variants.get(n, [])) >= 2]
        for name in names[:count]:
            picks.append((name, cls))
    return picks


def block_scale_clusters(b: Builder, families, prefix):
    for block, cls in _family_blocks(b, families, 0):
        variants = [v for v in b.variants.get(block) or [] if stable_variant(v)]
        texts = [b.variant_text(p) for p in variants]
        if len(set(texts)) < 2:
            continue
        plot = len(b.batch)
        x, y, z = b.pos(plot)
        first, last = variants[0], variants[-1]
        first_text = b.variant_text(first)
        last_text = b.variant_text(last)
        slug = block.split(':', 1)[1]
        ops = [
            setup(f'/setblock {x} {y} {z} {block}{first_text}', f'set-{slug}-0'),
            cmd(f'/execute if block {x} {y} {z} {block}{first_text}', f'assert-{slug}-0'),
            setup(f'/setblock {x} {y} {z} {block}{last_text}', f'set-{slug}-1'),
            cmd(f'/execute if block {x} {y} {z} {block}{last_text}', f'assert-{slug}-1'),
        ]
        if first_text != last_text:
            ops.append(cmd(f'/execute unless block {x} {y} {z} {block}{first_text}',
                           f'assert-{slug}-changed'))
        ops.append(cmd(f'/setblock {x} {y} {z} minecraft:air', f'clear-{slug}'))
        b.add(f'blocks:{prefix}_{slug}', f'{block} property round-trip ({cls})',
              'block', ops, cls)


def block_update_auto_clusters(b: Builder, families, prefix):
    offsets = {'north': (0, 0, -1), 'south': (0, 0, 1), 'east': (1, 0, 0), 'west': (-1, 0, 0)}
    for block, cls in _family_blocks(b, families, 0):
        variants = b.variants.get(block) or []
        if not variants:
            continue
        base = variants[0]
        direction = next((d for d in ('north', 'east', 'south', 'west')
                          if base.get(d) in ('true', 'false')), None)
        if not direction:
            continue
        off = variants
        false_variant = next((p for p in variants if p.get(direction) == 'false'), None)
        true_variant = next((p for p in variants if p.get(direction) == 'true'), None)
        if false_variant is None or true_variant is None:
            continue
        dx, dy, dz = offsets[direction]
        plot = len(b.batch)
        x, y, z = b.pos(plot)
        slug = block.split(':', 1)[1]
        base_text = b.variant_text(false_variant)
        on_text = b.variant_text(true_variant)
        ops = [
            setup(f'/setblock {x} {y} {z} {block}{base_text}', f'set-{slug}'),
            cmd(f'/execute if block {x} {y} {z} {block}{base_text}', f'{slug}-off'),
            setup(f'/setblock {x + dx} {y + dy} {z + dz} minecraft:stone', f'support-{slug}'),
            {'op': 'tick', 'n': 2, 'record': True},
            cmd(f'/execute if block {x} {y} {z} {block}{on_text}', f'{slug}-on'),
            setup(f'/setblock {x + dx} {y + dy} {z + dz} minecraft:air', f'unset-{slug}'),
            {'op': 'tick', 'n': 2, 'record': True},
            cmd(f'/execute if block {x} {y} {z} {block}{base_text}', f'{slug}-off-again'),
            cmd(f'/setblock {x} {y} {z} minecraft:air', f'clear-{slug}'),
        ]
        b.add(f'blocks:{prefix}_update_{slug}', f'{block} neighbour updateShape ({cls})',
              'block_update', ops, cls)


# Entities that despawn, explode or transform within a tick batch: no stable identity to observe.
EPHEMERAL = {'arrow', 'spectral_arrow', 'trident', 'snowball', 'egg', 'ender_pearl', 'eye_of_ender',
             'potion', 'splash_potion', 'lingering_potion', 'experience_bottle', 'firework_rocket',
             'fireball', 'small_fireball', 'dragon_fireball', 'wither_skull', 'breeze_wind_charge',
             'wind_charge', 'shulker_bullet', 'llama_spit', 'fishing_bobber', 'lightning_bolt',
             'ominous_item_spawner', 'area_effect_cloud', 'evoker_fangs', 'tnt', 'falling_block',
             'item', 'experience_orb', 'ender_dragon'}


def _stable_entity_ids(b: Builder):
    return sorted(set(b.entity_types) - _entity_covered_ids(b) - {'minecraft:player'}
                  - {f'minecraft:{name}' for name in EPHEMERAL})


def _entity_covered_ids(b: Builder):
    covered = {e for e, _c, _x, _t in ENTITY_CASES}
    covered |= {e for e, _c, _x, _t, _br in AI_SCALE_CASES}
    return covered


def _split_living(b: Builder, eid):
    data = b.entity_types[eid]
    return 'attributes' in data


def ai_tick_rest_clusters(b: Builder, limit=None):
    """Remaining stable summonable entities through the real tick op (net-new ids)."""
    remaining = _stable_entity_ids(b)
    if limit is not None:
        remaining = remaining[:limit]
    for eid in remaining:
        cls = eid.split(':', 1)[1]
        living = _split_living(b, eid)
        plot = len(b.batch)
        x, y, z = b.pos(plot, dx=7, dz=7, dy=1)
        sel = b.sel(plot, eid)
        if living:
            nbt = ('{NoAI:0b,Silent:1b,Invulnerable:1b,PersistenceRequired:1b,NoGravity:1b,'
                   'Tags:["turbo_rest"]}')
        else:
            nbt = '{Silent:1b,NoGravity:1b,Tags:["turbo_rest"],Motion:[0.25,0.0,0.0]}'
        ops = [
            {'op': 'sync_randoms', 'uniquifier': 94000 + plot,
             'entity_id': 9_400_000 + 1000 * plot, 'level_seed': 61000 + plot},
            setup(f'/summon {eid} {x}.5 {y} {z}.5 {nbt}', f'summon-{cls}'),
            witness(f'/execute if entity {sel}', 'identity-summon'),
            cmd(f'/execute if data entity {sel} {{Tags:["turbo_rest"]}}', 'tags-pre', expect_result=1),
            cmd(f'/data get entity {sel} Air', 'air-pre'),
        ]
        if not living:
            ops.append(cmd(f'/data get entity {sel} Motion[0]', 'motion-x-pre'))
        else:
            # A living mob ticks its portal cooldown down; that delta is the AI tick witness.
            ops.append(cmd(f'/data get entity {sel} Health', 'health-pre'))
            ops.append(setup(f'/data merge entity {sel} {{PortalCooldown:10}}', 'portal-cooldown'))
            ops.append(cmd(f'/data get entity {sel} PortalCooldown', 'before-portal'))
        ops.append({'op': 'tick', 'n': 20, 'record': True})
        if living:
            ops.append(cmd(f'/data get entity {sel} PortalCooldown', 'after-portal'))
        ops.append(cmd(f'/data get entity {sel} Tags[0]', 'tags-post'))
        ops.append(cmd(f'/data get entity {sel} Air', 'air-post'))
        if not living:
            ops.append(cmd(f'/data get entity {sel} Motion[0]', 'motion-x-post'))
        ops.append(cmd(f'/kill {sel}', 'kill', expect_result=1))
        b.add(f'ai_tick_rest:{cls}', f'{eid} seeded 20-tick entity tick', 'ai_tick', ops, None)


GROUND_MOB_CLASSES = [
    'Zombie', 'Drowned', 'Husk', 'WitherSkeleton', 'Creeper', 'Enderman', 'Spider',
    'CaveSpider', 'Silverfish', 'Endermite', 'Pillager', 'Evoker', 'Vindicator', 'Witch',
    'Pig', 'Sheep', 'Cow', 'Chicken', 'Rabbit', 'Fox', 'Ocelot', 'Wolf', 'Cat', 'Horse',
    'Llama', 'ZombieHorse', 'PolarBear', 'Panda', 'Goat', 'Armadillo', 'Piglin', 'Hoglin',
    'Zoglin', 'Warden', 'Creaking', 'Sniffer', 'Camel', 'IronGolem', 'SnowGolem', 'Villager',
    'WanderingTrader', 'Skeleton', 'Stray', 'Bogged', 'ZombieVillager', 'ZombifiedPiglin',
    'PiglinBrute', 'Ravager', 'Illusioner', 'Mule', 'Donkey', 'TraderLlama',
]


def ai_tick_ground_clusters(b: Builder, limit=None):
    """Grounded subset: no NoGravity, barrier plot, OnGround/FallDistance scalars."""
    by_class = {}
    for eid, cls, extra, tags in ENTITY_CASES:
        by_class.setdefault(cls, (eid, extra, tags))
    for eid, cls, extra, tags, _brains in AI_SCALE_CASES:
        by_class.setdefault(cls, (eid, extra, tags))
    cases = [(cls, *by_class[cls]) for cls in GROUND_MOB_CLASSES
             if cls in by_class and by_class[cls][0] in b.entity_ids]
    if limit is not None:
        cases = cases[:limit]
    for cls, eid, extra, tags in cases:
        plot = len(b.batch)
        x, y, z = b.pos(plot, dx=7, dz=7, dy=1)
        sel = b.sel(plot, eid)
        nbt = ('{NoAI:0b,Silent:1b,Invulnerable:1b,PersistenceRequired:1b'
               + (',' + extra[1:-1] if extra not in ('{}', '') else '') + ',Tags:["turbo_ground"]}')
        ops = [
            {'op': 'sync_randoms', 'uniquifier': 95000 + plot,
             'entity_id': 9_500_000 + 1000 * plot, 'level_seed': 71000 + plot},
            setup('/time set midnight', 'midnight'),
            setup(f'/summon {eid} {x}.5 {y + 1} {z}.5 {nbt}', f'summon-{cls}'),
            witness(f'/execute if entity {sel}', 'identity-summon'),
            cmd(f'/execute if data entity {sel} {{Tags:["turbo_ground"]}}', 'tags-pre', expect_result=1),
            cmd(f'/data get entity {sel} OnGround', 'onground-before'),
            cmd(f'/data get entity {sel} FallDistance', 'falldistance-before'),
            cmd(f'/data get entity {sel} Health', 'health-pre'),
        ]
        for tag in tags:
            ops.append(cmd(f'/data get entity {sel} {tag}', f'{tag.replace(".", "-")}-pre'))
        ops.append({'op': 'tick', 'n': 20, 'record': True})
        ops.append(cmd(f'/data get entity {sel} OnGround', 'onground-after'))
        ops.append(cmd(f'/data get entity {sel} FallDistance', 'falldistance-after'))
        ops.append(cmd(f'/data get entity {sel} Motion[1]', 'motion-y-post'))
        ops.append(cmd(f'/data get entity {sel} Health', 'health-post'))
        ops.append(cmd(f'/data get entity {sel} Air', 'air-post'))
        ops.append(cmd(f'/data get entity {sel} Fire', 'fire-post'))
        for tag in tags:
            ops.append(cmd(f'/data get entity {sel} {tag}', f'{tag.replace(".", "-")}-post'))
        ops.append(cmd(f'/kill {sel}', 'kill', expect_result=1))
        b.add(f'ai_tick_ground:{cls}', f'{eid} grounded 20-tick AI', 'ai_tick', ops, cls)


BE_REST_CASES = [
    ('minecraft:vault', 'VaultBlockEntity'),
    ('minecraft:calibrated_sculk_sensor', 'CalibratedSculkSensorBlockEntity'),
    ('minecraft:copper_golem_statue', 'CopperGolemStatueBlockEntity'),
    ('minecraft:creaking_heart', 'CreakingHeartBlockEntity'),
    ('minecraft:end_gateway', 'TheEndGatewayBlockEntity'),
    ('minecraft:end_portal', 'TheEndPortalBlockEntity'),
    ('minecraft:oak_hanging_sign', 'HangingSignBlockEntity'),
    ('minecraft:jigsaw', 'JigsawBlockEntity'),
    ('minecraft:potent_sulfur', 'PotentSulfurBlockEntity'),
    ('minecraft:sculk_sensor', 'SculkSensorBlockEntity'),
    ('minecraft:oak_shelf', 'ShelfBlockEntity'),
    ('minecraft:oak_sign', 'SignBlockEntity'),
    ('minecraft:skeleton_skull', 'SkullBlockEntity'),
    ('minecraft:test_block', 'TestBlockEntity'),
    ('minecraft:test_instance_block', 'TestInstanceBlockEntity'),
]


def be_rest_clusters(b: Builder):
    for block, be_cls in BE_REST_CASES:
        source = _be_file(be_cls)
        if source is None:
            continue
        keys = extract_be_keys_inherited(source)
        scalar = [(k, v) for k, v in keys.items() if v in ('int', 'long', 'float', 'bool', 'string', 'intarray')]
        skip = {'Age', 'CookTime', 'CookingTotalTime', 'BurnTime', 'FuelTime', 'TicksSinceLastUse',
                'cooking_time_spent', 'cooking_total_time', 'lit_time_remaining', 'lit_total_time',
                'speed_multiplier'}
        chosen = [kv for kv in scalar if kv[0] not in skip][:2]
        plot = len(b.batch)
        x, y, z = b.pos(plot)
        cx = x + 8
        ops = [setup(f'/setblock {x} {y} {z} {block}', f'place-{be_cls}'),
               witness(f'/execute if block {x} {y} {z} {block}', 'identity-block'),
               witness(f'/execute if data block {x} {y} {z} id', 'id-before')]
        merged = []
        for i, (key, kind) in enumerate(chosen):
            value = snbt_value(kind, i)
            if value is None:
                continue
            merged.append((key, value))
            ops.append(setup(f'/data merge block {x} {y} {z} {{{key}:{value}}}', f'merge-{key}'))
            ops.append(witness(f'/execute if data block {x} {y} {z} {key}', f'merged-before-{key}'))
            ops.append(cmd(f'/data get block {x} {y} {z} {key}', f'{key}-before-tick'))
        ops.append(cmd(f'/clone {x} {y} {z} {x} {y} {z} {cx} {y} {z}', 'clone', expect_result=1))
        ops.append(witness(f'/execute if data block {cx} {y} {z} id', 'clone-id'))
        ops.append(cmd(f'/data get block {cx} {y} {z} id', 'clone-id-value'))
        for key, value in merged:
            ops.append(witness(f'/execute if data block {cx} {y} {z} {{{key}:{value}}}', f'clone-{key}'))
        ops.append({'op': 'tick', 'n': 1, 'record': True})
        ops.append(witness(f'/execute if data block {x} {y} {z} id', 'id-after-tick'))
        ops.append(cmd(f'/data get block {x} {y} {z} id', 'id-after-tick-value'))
        for key, _value in merged:
            ops.append(witness(f'/execute if data block {x} {y} {z} {key}', f'after-tick-{key}-kept'))
            ops.append(cmd(f'/data get block {x} {y} {z} {key}', f'after-tick-{key}'))
        ops.append(cmd(f'/setblock {x} {y} {z} minecraft:air', f'clear-{be_cls}'))
        b.add(f'block_entity_rest:{be_cls}', f'{block} inherited NBT round-trip', 'block_entity', ops, None)


def entity_rest_clusters(b: Builder, limit=None):
    """Non-AI tail of the summonable registry (non-living/vehicles/displays)."""
    remaining = _stable_entity_ids(b)
    # The AI rest matrix claims the first 60, so this domain covers the remaining tail.
    tail = remaining[60:]
    if limit is not None:
        tail = tail[:limit]
    for eid in tail:
        cls = eid.split(':', 1)[1]
        plot = len(b.batch)
        x, y, z = b.pos(plot, dx=7, dz=7, dy=1)
        sel = b.sel(plot, eid)
        nbt = '{Silent:1b,NoGravity:1b,Tags:["turbo_entity_rest"]}'
        ops = [
            {'op': 'sync_randoms', 'uniquifier': 96000 + plot,
             'entity_id': 9_600_000 + 1000 * plot, 'level_seed': 81000 + plot},
            setup(f'/summon {eid} {x}.5 {y} {z}.5 {nbt}', f'summon-{cls}'),
            witness(f'/execute if entity {sel}', 'identity-summon'),
            cmd(f'/execute if data entity {sel} {{Tags:["turbo_entity_rest"]}}', 'tags-pre',
                expect_result=1),
            cmd(f'/data get entity {sel} Air', 'air-pre'),
            cmd(f'/data get entity {sel} Fire', 'fire-pre'),
            {'op': 'tick', 'n': 5, 'record': True},
            cmd(f'/execute if data entity {sel} {{Tags:["turbo_entity_rest"]}}', 'tags-post',
                expect_result=1),
            cmd(f'/data get entity {sel} Air', 'air-post'),
            cmd(f'/kill {sel}', 'kill', expect_result=1),
        ]
        b.add(f'entity_rest:{cls}', f'{eid} summon/NBT/tick', 'entity', ops, None)


DOMAINS = ['blocks', 'block_entities', 'entities', 'random_tick', 'ai_tick', 'batch1',
           'random_tick_scale', 'ai_tick_scale', 'block_entities_scale', 'random_tick_rest',
           'ai_tick_scale_2', 'ai_tick_scale_3', 'blocks_scale_2', 'blocks_scale_3',
           'entities_be_rest']
DOMAIN_OPS = {'random_tick': {'random_tick'}, 'random_tick_scale': {'random_tick'},
              'random_tick_rest': {'random_tick'}, 'all': {'random_tick'}}
DOCS = {
    'blocks': 'Block placement, property round-trips and neighbour/updateShape flakes.',
    'block_entities': 'Block-entity /setblock + NBT merge/get + /clone survival.',
    'entities': 'Entity /summon + NBT, /damage and tick checks.',
    'random_tick': 'Seeded single-position random-tick oracle-op cases (needs #7963).',
    'ai_tick': 'Seeded AI tick cases through the real tick op.',
    'batch1': 'Selected cross-domain mega batch (first factory batch).',
    'random_tick_scale': 'Seeded random-tick fixtures: precondition, identity witness, full outcome probe.',
    'ai_tick_scale': 'Seeded 20-tick AI with a portal-cooldown pair and scalar/brain reads.',
    'block_entities_scale': 'Inherited NBT keys + three tick-stepped block entities.',
    'random_tick_rest': 'Rest of the random-tick pool: property-level outcome probes.',
    'ai_tick_scale_2': 'Remaining summonable entities through the real tick op.',
    'ai_tick_scale_3': 'Grounded 20-tick AI subset: OnGround/FallDistance without NoGravity.',
    'blocks_scale_2': 'Stairs/slabs/walls/fences/gates/doors/trapdoors/buttons/plates.',
    'blocks_scale_3': 'Redstone/copper/candles/beds/banners/sculk/pots/amethyst/cauldrons.',
    'entities_be_rest': 'Remaining summonable entities and block-entity types.',
}


def write_one(stem, clusters, doc_key=None):
    """Write one matrix, its mega harness and a source-only declaration; plot indices stay as built."""
    out = runtime()['out']
    out.mkdir(parents=True, exist_ok=True)
    validate_clusters(clusters)
    path = out / f'matrix_{stem}.json'
    path.write_text(json.dumps({'domain': stem, 'clusters': clusters}, indent=1) + '\n', encoding='utf-8')
    if not clusters:
        return path
    doc = DOCS.get(doc_key or stem, 'Generated mega batch.')
    harness = out / f'wave1_{stem}_mega.py'
    harness.write_text(f'''#!/usr/bin/env python3
"""{doc}

Generated by tools/gen_parity_matrix.py from the pinned 26.3 registries and
decompiled sources; do not edit by hand. Run all clusters in one JVM + Sunrise
boot:

    python3 .local/turbo/wave1_{stem}_mega.py [--binary PATH] [--only ID,...]
"""
from pathlib import Path
import sys
ROOT = Path(__file__).absolute().parents[2]
sys.path.insert(0, str(ROOT))
from tools import mega_harness_driver as m

if __name__ == '__main__':
    m.main(['--matrix', str(Path(__file__).with_name('matrix_{stem}.json')), '--root', str(ROOT),
            *sys.argv[1:]])
''', encoding='utf-8')
    harness.chmod(0o755)
    commands = [op['cmd'] for c in clusters for op in c['ops']
                if op['op'] == 'cmd' and op.get('record', True)]
    decl = out / f'decl_wave1_{stem}_mega.py'
    decl.write_text('# Generated by tools/gen_parity_matrix.py; source-only coverage declaration.\n'
                    'CASE_COMMANDS = [\n' +
                    ''.join('    ' + repr(c) + ',\n' for c in commands) + ']\n', encoding='utf-8')
    return path


def write_matrices(b: Builder, name='all'):
    allc = b.batch
    if name != 'all':
        return [write_one(name, allc, name)]
    groups = [(kind, [c for c in allc if c['kind'] == kind])
              for kind in ('block', 'block_update', 'block_entity', 'entity', 'random_tick', 'ai_tick')]
    written = []
    by_kind = dict(groups)
    written.append(write_one('blocks', by_kind['block'] + by_kind['block_update'], 'blocks'))
    written.append(write_one('block_entities', by_kind['block_entity'], 'block_entities'))
    written.append(write_one('entities', by_kind['entity'], 'entities'))
    written.append(write_one('random_tick', by_kind['random_tick'], 'random_tick'))
    written.append(write_one('ai_tick', by_kind['ai_tick'], 'ai_tick'))
    path = runtime()['out'] / 'matrix_all.json'
    validate_clusters(allc)
    path.write_text(json.dumps({'domain': 'all', 'clusters': allc}, indent=1) + '\n', encoding='utf-8')
    written.append(path)
    return written


def build(domain):
    prepared = runtime()['prepared']
    b = Builder(load(prepared / 'facts.json'), load(prepared / 'block-behaviours.json'),
                load(prepared / 'entity-types.json'))
    if domain == 'all':
        block_state_clusters(b)
        update_shape_clusters(b)
        block_entity_clusters(b)
        entity_clusters(b)
        random_tick_clusters(b)
        random_tick_scale_clusters(b)
        ai_tick_scale_clusters(b)
        random_tick_rest_clusters(b)
        ai_tick_rest_clusters(b, limit=60)
        ai_tick_ground_clusters(b)
        block_scale_clusters(b, BLOCKS_SCALE_2_FAMILIES, 's2')
        block_update_auto_clusters(b, BLOCK_UPDATE_FAMILIES, 's2')
        block_scale_clusters(b, BLOCKS_SCALE_3_FAMILIES, 's3')
        block_update_auto_clusters(b, BLOCK_UPDATE_FAMILIES, 's3')
        entity_rest_clusters(b)
        be_rest_clusters(b)
    elif domain == 'blocks':
        block_state_clusters(b)
        update_shape_clusters(b)
    elif domain == 'block_entities':
        block_entity_clusters(b)
    elif domain == 'entities':
        entity_clusters(b)
    elif domain == 'ai_tick':
        ai_tick_clusters(b)
    elif domain == 'random_tick':
        random_tick_clusters(b)
    elif domain == 'batch1':
        block_state_clusters(b, limit=7)
        update_shape_clusters(b, limit=3)
        block_entity_clusters(b, limit=8)
        entity_clusters(b, limit=14)
    elif domain == 'random_tick_scale':
        random_tick_scale_clusters(b)
    elif domain == 'ai_tick_scale':
        ai_tick_scale_clusters(b)
    elif domain == 'block_entities_scale':
        block_entity_clusters(b, picks=BLOCK_ENTITY_SCALE_PICKS, tick_n=3)
    elif domain == 'random_tick_rest':
        random_tick_rest_clusters(b)
    elif domain == 'ai_tick_scale_2':
        ai_tick_rest_clusters(b, limit=60)
    elif domain == 'ai_tick_scale_3':
        ai_tick_ground_clusters(b)
    elif domain == 'blocks_scale_2':
        block_scale_clusters(b, BLOCKS_SCALE_2_FAMILIES, 's2')
        block_update_auto_clusters(b, BLOCK_UPDATE_FAMILIES, 's2')
    elif domain == 'blocks_scale_3':
        block_scale_clusters(b, BLOCKS_SCALE_3_FAMILIES, 's3')
        block_update_auto_clusters(b, BLOCK_UPDATE_FAMILIES, 's3')
    elif domain == 'entities_be_rest':
        entity_rest_clusters(b)
        be_rest_clusters(b)
    else:
        raise SystemExit(f'unknown domain {domain!r}; try --list')
    return b


BLOCK_ENTITY_SCALE_PICKS = [
    'minecraft:furnace', 'minecraft:blast_furnace', 'minecraft:smoker',
    'minecraft:brewing_stand', 'minecraft:campfire', 'minecraft:soul_campfire',
    'minecraft:beehive', 'minecraft:bee_nest', 'minecraft:jukebox',
    'minecraft:lectern', 'minecraft:barrel', 'minecraft:chest',
    'minecraft:trapped_chest', 'minecraft:hopper', 'minecraft:dispenser',
    'minecraft:dropper', 'minecraft:chiseled_bookshelf', 'minecraft:decorated_pot',
    'minecraft:crafter', 'minecraft:trial_spawner', 'minecraft:vault',
    'minecraft:beacon', 'minecraft:conduit', 'minecraft:structure_block',
    'minecraft:command_block', 'minecraft:comparator', 'minecraft:daylight_detector',
    'minecraft:shulker_box', 'minecraft:ender_chest', 'minecraft:spawner',
    'minecraft:white_banner', 'minecraft:bell', 'minecraft:enchanting_table',
    'minecraft:suspicious_sand', 'minecraft:suspicious_gravel', 'minecraft:end_gateway',
]


def static_noop_flags(clusters):
    """Pre-check: a tick plot with no state assertion can never show a change (NOOP_SUSPECT)."""
    flags = []
    for cluster in clusters:
        ops = cluster.get('ops') or []
        advances = [op for op in ops if op['op'] in ('tick', 'random_tick')]
        if not advances:
            continue
        asserted = [op for op in ops if op['op'] == 'cmd' and op.get('record', True)]
        state = [op for op in asserted
                 if re.search(r'\b(?:execute if block|execute if data|data get)\b', op.get('cmd', ''))]
        reason = None
        if not state:
            reason = 'no block/NBT state assertion after a tick'
        elif cluster.get('kind') == 'random_tick':
            outcomes = [op.get('label', '') for op in asserted
                        if re.search(r'outcome-\d+$', op.get('label') or '')]
            if not outcomes:
                reason = 'random_tick has no outcome assertion'
            elif not any(int(re.search(r'outcome-(\d+)$', label).group(1)) > 0 for label in outcomes):
                reason = 'random_tick only asserts the initial state'
        if reason:
            flags.append({'cluster': cluster['id'], 'kind': cluster.get('kind'), 'reason': reason})
    return flags


def validate_clusters(clusters):
    """Fail the fixture at generation time when an op cannot be replayed by the harness."""
    errors, ids = [], set()
    for cluster in clusters:
        cid = cluster.get('id')
        if not cid or cid in ids:
            errors.append(f'duplicate or missing cluster id: {cid!r}')
        ids.add(cid)
        ops = cluster.get('ops')
        if not isinstance(ops, list) or not ops:
            errors.append(f'{cid}: no ops')
            continue
        if not isinstance(cluster.get('plot'), int) or cluster['plot'] < 0:
            errors.append(f'{cid}: bad plot {cluster.get("plot")!r}')
        for op in ops:
            kind = op.get('op')
            if kind == 'cmd':
                if not isinstance(op.get('cmd'), str) or not op.get('cmd'):
                    errors.append(f'{cid}: cmd op without text')
                if not op.get('label'):
                    errors.append(f'{cid}: cmd op without a label')
                if 'expect_result' in op and not isinstance(op['expect_result'], int):
                    errors.append(f'{cid}: expect_result must be an integer')
            elif kind == 'tick':
                if not isinstance(op.get('n', 1), int) or not 1 <= op.get('n', 1) <= 4096:
                    errors.append(f'{cid}: tick n outside 1..4096')
            elif kind == 'random_tick':
                pos = op.get('pos')
                if not (isinstance(pos, list) and len(pos) == 3 and all(isinstance(v, int) for v in pos)):
                    errors.append(f'{cid}: random_tick needs three integer coordinates')
                elif not (-30_000_000 <= pos[0] <= 30_000_000 and -2032 <= pos[1] <= 2031
                          and -30_000_000 <= pos[2] <= 30_000_000):
                    errors.append(f'{cid}: random_tick pos outside level bounds')
                if not isinstance(op.get('n', 1), int) or not 0 <= op.get('n', 1) <= 4096:
                    errors.append(f'{cid}: random_tick n outside 0..4096')
            elif kind == 'sync_randoms':
                for field in ('uniquifier', 'entity_id', 'level_seed'):
                    if not isinstance(op.get(field), int):
                        errors.append(f'{cid}: sync_randoms needs integer {field}')
            elif not isinstance(kind, str):
                errors.append(f'{cid}: op without a kind')
        for label in cluster.get('require_any') or ():
            if not any(op.get('label') == label for op in ops):
                errors.append(f'{cid}: require_any names an absent label {label!r}')
    if errors:
        raise ValueError('parity matrix: ' + '; '.join(errors[:12]))


def validate_matrix(data):
    """Cheap schema check for a cached matrix file; returns a list of problems."""
    if not isinstance(data, dict) or not isinstance(data.get('clusters'), list):
        return ['not an object with a clusters list']
    if not data['clusters']:
        return ['no clusters']
    try:
        validate_clusters(data['clusters'])
    except ValueError as error:
        return [str(error)]
    return []


def required_harness_ops(domains):
    ops = set()
    for domain in domains:
        ops |= DOMAIN_OPS.get(domain, set())
    return ops


HARNESS_SOURCE = 'crates/sunrise-gameplay/src/game/administration/command_harness.rs'


def missing_harness_ops(root, domains):
    """Harness ops a domain needs that this checkout does not implement yet."""
    needed = required_harness_ops(domains)
    if not needed:
        return []
    source = parity_paths.resolve_root(root) / HARNESS_SOURCE
    try:
        text = source.read_text(encoding='utf-8', errors='ignore')
    except OSError:
        return sorted(needed)
    return sorted(op for op in needed if f'"{op}" =>' not in text)


def harness_op_error(root, domains):
    """Tell the caller exactly which harness op is missing from the checked-out #7963 dependency."""
    missing = missing_harness_ops(root, domains)
    if not missing:
        return None
    issues = ', '.join(f'{op} ({HARNESS_OPS.get(op, "?")})' for op in missing)
    return (f'parity matrix: this domain needs the command-harness op {issues}, which is not in '
            f'{HARNESS_SOURCE}; merge that PR first or build the non-random-tick domains '
            '(--domain blocks, --domain entities, ...).')


def generate(root, domains=None, verify_non_noop=False):
    """Generate the requested domains under one root and return the written matrix paths."""
    base = configure(root)
    domains = list(domains or DOMAINS)
    error = harness_op_error(base, domains)
    if error:
        raise SystemExit(error)
    written, noop_failed = [], False
    for domain in domains:
        b = build(domain)
        flags = static_noop_flags(b.batch) if verify_non_noop else []
        if flags:
            noop_failed = True
            for flag in flags:
                print(f'  NOOP_SUSPECT {flag["cluster"]} ({flag["kind"]}): {flag["reason"]}')
        written += write_matrices(b, domain) if domain != 'all' else write_matrices(b, 'all')
        blocks = [c for c in b.batch if c['kind'] in ('block', 'block_update')]
        bes = [c for c in b.batch if c['kind'] == 'block_entity']
        ents = [c for c in b.batch if c['kind'] == 'entity']
        rts = [c for c in b.batch if c['kind'] == 'random_tick']
        ais = [c for c in b.batch if c['kind'] == 'ai_tick']
        records = sum(1 for c in b.batch for op in c['ops'] if op['op'] == 'cmd' and op.get('record', True))
        print(f'{domain}: {len(b.batch)} clusters ({len(blocks)} block, {len(bes)} block-entity, '
              f'{len(ents)} entity, {len(rts)} random-tick, {len(ais)} ai-tick), {records} asserted records, '
              f'{sum(1 for c in b.batch if c["wave1_ready"])} wave1_ready')
    return written, noop_failed


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--root', help='Sunrise checkout root (default: SUNRISE_ROOT, git root, or cwd)')
    parser.add_argument('--domain', action='append', dest='domains',
                        help='build only this domain (repeatable)')
    parser.add_argument('--list', action='store_true', help='list domains and their harness-op needs')
    parser.add_argument('--verify-non-noop', action='store_true',
                        help='flag tick plots that cannot show an observable state change')
    args = parser.parse_args(argv)
    root = parity_paths.resolve_root(args.root)
    configure(root)
    if args.list:
        needing = required_harness_ops(DOMAINS)
        missing = missing_harness_ops(root, DOMAINS)
        print(f'root: {root}')
        print(f'prepared: {runtime()["prepared"]}')
        print(f'output: {runtime()["out"]}')
        for domain in DOMAINS:
            ops = ', '.join(sorted(DOMAIN_OPS.get(domain, ()))) or '-'
            print(f'{domain:24} harness ops: {ops}')
        print(f'harness ops needed: {", ".join(sorted(needing)) or "-"}'
              + (f'; missing: {", ".join(missing)}' if missing else '; all present'))
        return 0
    domains = args.domains or DOMAINS
    _, noop_failed = generate(root, domains, args.verify_non_noop)
    return 1 if (args.verify_non_noop and noop_failed) else 0


if __name__ == '__main__':
    sys.exit(main())
