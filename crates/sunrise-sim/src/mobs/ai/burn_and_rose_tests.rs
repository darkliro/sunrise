use super::*;
use std::sync::Arc;
use sunrise_world::registry::BlockRegistry;

fn build_with(block: &'static str) -> impl FnOnce(&mut crate::world::World, &BlockRegistry) {
    move |world, registry| {
        let stone = registry.default_state("minecraft:stone").unwrap();
        let state = registry.default_state(block).unwrap();
        for cx in -1..1 {
            for cz in -1..1 {
                world
                    .chunks
                    .insert((cx, cz), Arc::new(crate::chunk::Chunk::empty(cx, cz)));
            }
        }
        for x in -4..4 {
            for z in -4..4 {
                world.set(x, 63, z, stone).unwrap();
            }
        }
        world.set(0, 64, 0, state).unwrap();
    }
}

/// Vanilla 26.3 witness recorded by `tools/test_first_tick_lava_burn_parity.py`: a NoAI pig in lava or dry air on its first and later ticks.
#[test]
#[ignore = "run by tools/test_first_tick_lava_burn_parity.py"]
fn a_mob_loaded_in_lava_burns_on_its_first_tick() {
    let path = std::env::var("SUNRISE_FIRST_TICK_LAVA_BURN_WITNESS")
        .expect("run through tools/test_first_tick_lava_burn_parity.py, which records the witness");
    let witness = std::fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "missing witness {path} ({err}); run through tools/test_first_tick_lava_burn_parity.py"
        )
    });
    struct Row {
        in_lava: bool,
        initial_fire: i32,
        initial_absorption_bits: u32,
        ticks: usize,
        hurt_time: i32,
        fire: i32,
        health_bits: u32,
        absorption_bits: u32,
    }
    let mut rows = Vec::new();
    for line in witness.lines() {
        if line.is_empty() || line.starts_with('#') || line.starts_with("in_lava\t") {
            continue;
        }
        let mut cols = line.split('\t');
        let in_lava = match cols.next().unwrap() {
            "0" => false,
            "1" => true,
            other => panic!("unexpected in_lava flag {other} in {line}"),
        };
        let initial_fire: i32 = cols.next().unwrap().parse().unwrap();
        let initial_absorption_bits: u32 = u32::from_str_radix(cols.next().unwrap(), 16).unwrap();
        let ticks: usize = cols.next().unwrap().parse().unwrap();
        let hurt_time: i32 = cols.next().unwrap().parse().unwrap();
        let fire: i32 = cols.next().unwrap().parse().unwrap();
        let health_bits: u32 = u32::from_str_radix(cols.next().unwrap(), 16).unwrap();
        let absorption_bits: u32 = u32::from_str_radix(cols.next().unwrap(), 16).unwrap();
        assert!(
            cols.next().is_none(),
            "unexpected trailing column in {line}"
        );
        rows.push(Row {
            in_lava,
            initial_fire,
            initial_absorption_bits,
            ticks,
            hurt_time,
            fire,
            health_bits,
            absorption_bits,
        });
    }
    assert!(!rows.is_empty(), "empty 26.3 witness");
    let ran =
        crate::mobs::world::with_built_test_world(&[], build_with("minecraft:lava"), |w, types| {
            for row in &rows {
                let kind = Arc::new(types.types["minecraft:pig"].clone());
                let pos = if row.in_lava {
                    Vec3::new(0.5, 64.0, 0.5)
                } else {
                    Vec3::new(2.5, 64.0, 2.5)
                };
                let mut m = Mob::new(1, kind, pos, 0.0);
                register(&mut m);
                m.no_ai = true;
                m.persistent = true;
                m.fire_ticks = row.initial_fire;
                m.absorption = f32::from_bits(row.initial_absorption_bits);
                assert!(m.first_tick);
                let (mut lr, mut events) = (crate::health::TestLevel::new(0), Vec::new());
                for _ in 0..row.ticks {
                    events.clear();
                    assert!(tick(&mut m, w, &mut lr.level(), &mut events));
                }
                assert_eq!(
                    m.hurt_time, row.hurt_time,
                    "lava:{} Fire:{} abs:{:08x} ticks:{}",
                    row.in_lava, row.initial_fire, row.initial_absorption_bits, row.ticks
                );
                assert_eq!(
                    m.fire_ticks, row.fire,
                    "lava:{} Fire:{} abs:{:08x} ticks:{}",
                    row.in_lava, row.initial_fire, row.initial_absorption_bits, row.ticks
                );
                assert_eq!(
                    m.health.to_bits(),
                    row.health_bits,
                    "lava:{} Fire:{} abs:{:08x} ticks:{}",
                    row.in_lava,
                    row.initial_fire,
                    row.initial_absorption_bits,
                    row.ticks
                );
                assert_eq!(
                    m.absorption.to_bits(),
                    row.absorption_bits,
                    "lava:{} Fire:{} abs:{:08x} ticks:{}",
                    row.in_lava,
                    row.initial_fire,
                    row.initial_absorption_bits,
                    row.ticks
                );
            }
        });
    assert!(ran, "vanilla data is missing");
}

/// `LavaCauldronBlock.entityInside`: a pig in a lava cauldron is set alight and takes lava's
/// 4, as a cooking chicken farm needs; one standing on the rim is not inside (#455).
#[test]
#[ignore = "daily"]
fn a_mob_in_a_lava_cauldron_burns() {
    let ran = crate::mobs::world::with_built_test_world(
        &[],
        |world, registry| {
            build_with("minecraft:lava_cauldron")(world, registry);
            // A second cauldron with powder snow on top of it.
            let cauldron = registry.default_state("minecraft:lava_cauldron").unwrap();
            let snow = registry.default_state("minecraft:powder_snow").unwrap();
            world.set(-3, 64, -3, cauldron).unwrap();
            world.set(-3, 65, -3, snow).unwrap();
        },
        |w, types| {
            for (y, hurt) in [(64.25, true), (65.0, false)] {
                let kind = Arc::new(types.types["minecraft:pig"].clone());
                let mut m = Mob::new(1, kind, Vec3::new(0.5, y, 0.5), 0.0);
                register(&mut m);
                m.no_ai = true;
                m.no_gravity = true;
                let start = m.health;
                let (mut lr, mut events) = (crate::health::TestLevel::new(0), Vec::new());
                assert!(tick(&mut m, w, &mut lr.level(), &mut events));
                let expected = if hurt { start - 4.0 } else { start };
                assert_eq!(m.health, expected, "at y {y}");
                assert_eq!(m.fire_ticks > 0, hurt, "at y {y}");
            }

            let kind = Arc::new(types.types["minecraft:pig"].clone());
            let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.96875, 0.5), 0.0);
            register(&mut m);
            crate::mobs::finalize::set_baby(&mut m, true);
            m.previous = m.core.position;
            let start = m.health;
            let (mut lr, mut events) = (crate::health::TestLevel::new(0), Vec::new());
            // A baby fits between the walls: above the fill but within
            // the block bounds is still outside the inside shape.
            effects_from_blocks(&mut m, w, &mut lr.level(), &mut events);
            assert_eq!(m.fire_ticks, 0);
            assert_eq!(m.health, start);

            // Neither box overlaps the cauldron at the ends of the move,
            // but the sweep crosses it and ignites, thaws and hurts once.
            m.previous = Vec3::new(-0.5, 64.5, 0.5);
            m.core.position = Vec3::new(1.5, 64.5, 0.5);
            m.ticks_frozen = 100;
            effects_from_blocks(&mut m, w, &mut lr.level(), &mut events);
            assert_eq!(m.fire_ticks, 300);
            assert_eq!(m.health, start - 4.0);
            assert_eq!(m.ticks_frozen, 0);

            // The hurt runs after the ignition: a pig the lava kills is
            // already burning when it dies.
            let kind = Arc::new(types.types["minecraft:pig"].clone());
            let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.25, 0.5), 0.0);
            register(&mut m);
            m.previous = m.core.position;
            m.health = 1.0;
            effects_from_blocks(&mut m, w, &mut lr.level(), &mut events);
            assert!(!m.alive());
            assert_eq!(m.fire_ticks, 300);

            // CLEAR_FREEZE thaws a fire-immune mob, which the lava neither
            // lights nor hurts.
            let kind = Arc::new(types.types["minecraft:blaze"].clone());
            let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.25, 0.5), 0.0);
            register(&mut m);
            m.previous = m.core.position;
            m.ticks_frozen = 100;
            let (start, fire) = (m.health, m.fire_ticks);
            effects_from_blocks(&mut m, w, &mut lr.level(), &mut events);
            assert_eq!((m.ticks_frozen, m.fire_ticks, m.health), (0, fire, start));

            // Feet in the lava and back in the powder snow above, in one
            // step: the ignition comes first, so the burning pig melts the
            // snow before EXTINGUISH puts it out.
            let kind = Arc::new(types.types["minecraft:pig"].clone());
            let mut m = Mob::new(1, kind, Vec3::new(-2.5, 64.25, -2.5), 0.0);
            register(&mut m);
            m.previous = m.core.position;
            let start = m.health;
            events.clear();
            effects_from_blocks(&mut m, w, &mut lr.level(), &mut events);
            assert_eq!(m.health, start - 4.0);
            assert!(!m.is_on_fire());
            assert!(events.iter().any(|event| matches!(
                event,
                MobEvent::BreakBlock {
                    pos: [-3, 65, -3],
                    ..
                }
            )));
        },
    );
    assert!(ran, "vanilla data is missing");
}

fn golem(types: &crate::mobs::MobTypes) -> Mob {
    let kind = Arc::new(types.types["minecraft:iron_golem"].clone());
    let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.0, 0.5), 0.0);
    register(&mut m);
    m
}

fn zombie(types: &crate::mobs::MobTypes) -> Mob {
    let kind = Arc::new(types.types["minecraft:zombie"].clone());
    let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.0, 0.5), 0.0);
    register(&mut m);
    m.no_ai = true;
    m.random = sunrise_core::random::LegacyRandom::new(3);
    m
}

/// `Mob.isSunBurnTick`: `isInWaterOrRain() || isInPowderSnow || wasInPowderSnow`
/// is not burnable, so a zombie standing in powder snow only freezes. The
/// draws are the mob's own, so the answer over a run of them is fixed.
#[test]
#[ignore = "daily"]
fn powder_snow_keeps_a_zombie_from_burning_in_daylight() {
    let ran = crate::mobs::world::with_built_test_world(
        &[],
        build_with("minecraft:powder_snow"),
        |w, types| {
            let mut day = w.clone();
            day.monsters_burn = true;
            let mut m = zombie(types);
            let burns = |m: &mut Mob| (0..500).any(|_| sun_burn_tick(m, &day));
            assert!(!burns(&mut m), "in the powder snow at (0, 64, 0)");
            // The same mob out of it, in plain daylight: the same draws burn it.
            m.core.position = Vec3::new(3.5, 64.0, 3.5);
            assert!(!m.in_powder_snow);
            assert!(burns(&mut m), "in plain daylight");
            // Having been in the powder snow last tick (`wasInPowderSnow`).
            m.was_in_powder_snow = true;
            assert!(!burns(&mut m), "was in the powder snow");
            // It waits that one tick before the sun reaches it.
            m.was_in_powder_snow = false;
            assert!(burns(&mut m), "the tick after it stepped out");
        },
    );
    assert!(ran, "vanilla data is missing");
}

/// `PowderSnowBlock.entityInside`: a mob that is already burning destroys
/// the powder snow (`mobGriefing`) and is put out, once, and then no longer
/// catches fire there in daylight.
#[test]
#[ignore = "daily"]
fn a_burning_zombie_in_powder_snow_breaks_the_block_and_is_put_out() {
    let ran = crate::mobs::world::with_built_test_world(
        &[],
        build_with("minecraft:powder_snow"),
        |w, types| {
            let mut day = w.clone();
            day.monsters_burn = true;
            let mut m = zombie(types);
            m.ignite_for_ticks(100);
            assert!(m.is_on_fire());
            let (mut lr, mut events) = (crate::health::TestLevel::new(7), Vec::new());
            assert!(tick(&mut m, &day, &mut lr.level(), &mut events));
            let broken: Vec<([i32; 3], bool)> = events
                .iter()
                .filter_map(|e| match e {
                    MobEvent::BreakBlock { pos, drop, .. } => Some((*pos, *drop)),
                    _ => None,
                })
                .collect();
            assert_eq!(broken, vec![([0, 64, 0], false)], "the powder snow breaks");
            assert_eq!(m.fire_ticks, 0, "and puts the zombie out");
            events.clear();
            for _ in 0..200 {
                tick(&mut m, &day, &mut lr.level(), &mut events);
            }
            assert!(!m.removed, "the zombie stays");
            assert_eq!(m.fire_ticks, 0, "no sun burn while it stands in it");
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, MobEvent::BreakBlock { .. })),
                "nothing left to destroy"
            );
        },
    );
    assert!(ran, "vanilla data is missing");
}

/// `WitherRoseBlock.entityInside` tests the world difficulty and
/// `isInvulnerableTo(wither)`, not the regional difficulty of a fresh
/// chunk and not the hit timer: a golem that was just hurt still gets it.
#[test]
#[ignore = "daily"]
fn wither_rose_applies_wither_whatever_the_hit_timer_and_local_difficulty() {
    let ran = crate::mobs::world::with_built_test_world(
        &[],
        build_with("minecraft:wither_rose"),
        |w, types| {
            let mut m = golem(types);
            m.invulnerable = 15;
            assert_eq!(w.difficulty.base, 2);
            flower_contact_effects(&mut m, w);
            assert!(m.has_effect("minecraft:wither"), "normal difficulty");

            let mut peaceful = w.clone();
            peaceful.difficulty = crate::mobs::spawning::LocalDifficulty::new(0, 18000, 0, 0.0);
            let mut m = golem(types);
            flower_contact_effects(&mut m, &peaceful);
            assert!(!m.has_effect("minecraft:wither"), "peaceful");
        },
    );
    assert!(ran, "vanilla data is missing");
}

/// `Entity.checkInsideBlocks` runs `WitherRoseBlock.entityInside` for every
/// block the box sweeps between the tick's start and end: a zombie falling
/// three blocks in one tick (about terminal speed) passes through the
/// rose's cell between the two boxes and gets wither, while one standing
/// beside it does not.
#[test]
#[ignore = "daily"]
fn a_mob_falling_past_a_wither_rose_gets_wither_and_one_beside_it_does_not() {
    let ran = crate::mobs::world::with_built_test_world(
        &[],
        build_with("minecraft:wither_rose"),
        |w, types| {
            // Boxes 65..67 and 62..64: the rose's cell 64 is between them.
            let mut falling = zombie(types);
            falling.previous = Vec3::new(0.5, 65.0, 0.5);
            falling.core.position = Vec3::new(0.5, 62.0, 0.5);
            flower_contact_effects(&mut falling, w);
            assert!(
                falling.has_effect("minecraft:wither"),
                "inside the rose on the way past it"
            );

            let mut beside = zombie(types);
            beside.previous = Vec3::new(3.5, 64.0, 0.5);
            beside.core.position = Vec3::new(3.5, 64.0, 0.5);
            flower_contact_effects(&mut beside, w);
            assert!(!beside.has_effect("minecraft:wither"), "beside it");
        },
    );
    assert!(ran, "vanilla data is missing");
}

/// `applyEffectsFromBlocks` runs after `baseTick` counted the fire and
/// the invulnerable time down: standing in lava a golem reads Fire 300
/// (not 299) after its first tick, and the hit that tick starts has its
/// full invulnerable time.
#[test]
#[ignore = "daily"]
fn lava_ignites_to_the_full_time_and_hits_after_the_timers_count_down() {
    let mut test_level = crate::health::TestLevel::new(0);
    let level = &mut test_level.level();
    let ran =
        crate::mobs::world::with_built_test_world(&[], build_with("minecraft:lava"), |w, types| {
            let mut m = golem(types);
            m.no_ai = true;
            m.no_gravity = true;
            let mut events = Vec::new();
            let start = m.health;
            assert!(tick(&mut m, w, level, &mut events));
            assert_eq!(m.health, start - 4.0, "one lava hit");
            assert_eq!(m.fire_ticks, 300, "fire after the first tick");
            assert_eq!(m.invulnerable, 20, "the hit's own invulnerable time");
            for _ in 0..10 {
                assert!(tick(&mut m, w, level, &mut events));
            }
            assert_eq!(m.health, start - 8.0, "second hit on tick 11");
            assert_eq!(m.fire_ticks, 300);
        });
    assert!(ran, "the vanilla test resources must be available");
}
