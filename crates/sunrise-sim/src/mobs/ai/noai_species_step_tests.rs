use super::*;
use std::sync::Arc;

/// `Bee.aiStep`, `WanderingTrader.aiStep`, `Guardian.aiStep` and `Camel.tick` run without
/// AI: one tick counts a NoAI bee's `CannotEnterHiveTicks` and a trader's `DespawnDelay`
/// down, flops a guardian on land, and stands a camel sitting in water up (vanilla 26.3,
/// #2658).
#[test]
#[ignore = "daily"]
fn noai_mobs_still_run_their_own_ai_step() {
    let ran = crate::mobs::world::with_built_test_world(
        &[],
        |world, registry| {
            for cx in 0..2 {
                world
                    .chunks
                    .insert((cx, 0), Arc::new(crate::chunk::Chunk::empty(cx, 0)));
            }
            let stone = registry.default_state("minecraft:stone").unwrap();
            let water = registry.default_state("minecraft:water").unwrap();
            for x in 0..32 {
                for z in 0..16 {
                    world.set(x, 63, z, stone).unwrap();
                }
            }
            world.set(24, 64, 8, water).unwrap();
        },
        |w, types| {
            let mob = |id: &str, x: f64| {
                let kind = Arc::new(types.types[id].clone());
                let mut m = Mob::new(1, kind, Vec3::new(x, 64.0, 8.5), 0.0);
                m.no_ai = true;
                m.persistent = true;
                m.ground.on_ground = true;
                m
            };
            let (mut level, mut events) = (crate::health::TestLevel::new(0), Vec::new());
            let mut bee = mob("minecraft:bee", 2.5);
            super::super::bee::st(&mut bee).stay_out_of_hive = 20;
            assert!(tick(&mut bee, w, &mut level.level(), &mut events));
            assert_eq!(super::super::bee::get(&bee).unwrap().stay_out_of_hive, 19);

            let mut trader = mob("minecraft:wandering_trader", 8.5);
            trader.extra.ints[5] = 20;
            assert!(tick(&mut trader, w, &mut level.level(), &mut events));
            assert_eq!(trader.extra.ints[5], 19);

            let mut guardian = mob("minecraft:guardian", 14.5);
            assert!(tick(&mut guardian, w, &mut level.level(), &mut events));
            assert_eq!(guardian.core.velocity.y, 0.5);
            assert!(!guardian.ground.on_ground);

            let mut camel = mob("minecraft:camel", 24.5);
            camel.extra.camel_sitting = true;
            assert!(tick(&mut camel, w, &mut level.level(), &mut events));
            assert!(camel.fluids.in_water);
            assert!(!super::super::camel::sitting(&camel));
        },
    );
    assert!(ran, "vanilla data is missing");
}

/// A saved NoAI bee with an extreme hive and anger deadline ticks without overflowing.
#[test]
#[ignore = "daily"]
fn a_saved_noai_bee_with_extreme_hive_and_anger_ticks() {
    use sunrise_core::nbt::Tag;
    let ran = crate::mobs::world::with_test_world(&[], |w, types| {
        let kind = Arc::new(types.types["minecraft:bee"].clone());
        let fresh = Mob::new(1, kind.clone(), Vec3::new(2.5, 64.0, 8.5), 0.0);
        let mut saved = crate::entity_nbt::mob_to_nbt(
            &fresh,
            [1, 2, 3, 4],
            None,
            None,
            |_| None,
            &Default::default(),
        );
        let Tag::Compound(map) = &mut saved else {
            panic!("a mob saves a compound");
        };
        map.insert("NoAI".into(), Tag::Byte(1));
        map.insert(
            "hive_pos".into(),
            Tag::IntArray(vec![i32::MIN, 64, i32::MIN]),
        );
        map.insert("anger_end_time".into(), Tag::Long(i64::MAX));
        let mob_types = std::collections::HashMap::from([(kind.id.clone(), kind)]);
        let mut bee = crate::entity_nbt::mob_from_nbt(&saved, &mob_types, 1, None).unwrap();
        assert!(bee.no_ai);
        bee.age = 19;
        let mut w = w.clone();
        w.game_time = -1;
        assert!(super::super::bee::angry(&bee, &w));
        let (mut level, mut events) = (crate::health::TestLevel::new(0), Vec::new());
        assert!(tick(&mut bee, &w, &mut level.level(), &mut events));
        let b = super::super::bee::get(&bee).unwrap();
        assert_eq!(b.hive, None, "a hive 2^31 blocks away is too far");
        assert_eq!(b.anger_end, i64::MAX);
    });
    assert!(ran, "vanilla data is missing");
}

/// A saved `TicksFrozen` at an int extreme thaws with Java's wrapping `Math.max(0, ticks - 2)`.
#[test]
#[ignore = "daily"]
fn a_saved_noai_bee_with_extreme_ticks_frozen_thaws_like_vanilla() {
    use sunrise_core::nbt::Tag;
    let ran = crate::mobs::world::with_test_world(&[], |w, types| {
        let kind = Arc::new(types.types["minecraft:bee"].clone());
        let mob_types = std::collections::HashMap::from([(kind.id.clone(), kind.clone())]);
        for (saved_ticks, thawed) in [(i32::MIN, i32::MAX - 1), (i32::MAX, i32::MAX - 2)] {
            let fresh = Mob::new(1, kind.clone(), Vec3::new(2.5, 64.0, 8.5), 0.0);
            let mut saved = crate::entity_nbt::mob_to_nbt(
                &fresh,
                [1, 2, 3, 4],
                None,
                None,
                |_| None,
                &Default::default(),
            );
            let Tag::Compound(map) = &mut saved else {
                panic!("a mob saves a compound");
            };
            map.insert("NoAI".into(), Tag::Byte(1));
            map.insert("TicksFrozen".into(), Tag::Int(saved_ticks));
            let mut bee = crate::entity_nbt::mob_from_nbt(&saved, &mob_types, 1, None).unwrap();
            assert!(bee.no_ai);
            assert_eq!(bee.ticks_frozen, saved_ticks);
            let (mut level, mut events) = (crate::health::TestLevel::new(0), Vec::new());
            tick(&mut bee, w, &mut level.level(), &mut events);
            assert_eq!(bee.ticks_frozen, thawed);
        }
    });
    assert!(ran, "vanilla data is missing");
}
