use super::*;
use crate::mobs::world::with_test_world;

#[test]
#[ignore = "daily"]
fn zombie_horse_sunburn_checks_body_not_head() {
    assert!(with_test_world(&[], |world, types| {
        let mut world = world.clone();
        world.monsters_burn = true;
        let mut horse = Mob::new(
            1,
            std::sync::Arc::new(types.types["minecraft:zombie_horse"].clone()),
            Vec3::ZERO,
            0.0,
        );
        horse.extra.set_slot_id(
            sunrise_items::equipment::HEAD,
            Some("minecraft:iron_helmet".into()),
        );
        let mut events = Vec::new();
        for _ in 0..1000 {
            burn_undead(&mut horse, &world, &mut events);
        }
        assert!(horse.fire_ticks > 0);
        assert!(events.is_empty());
        horse.fire_ticks = 0;
        horse
            .extra
            .set_body(Some("minecraft:leather_horse_armor".into()));
        for _ in 0..1000 {
            burn_undead(&mut horse, &world, &mut events);
        }
        assert_eq!(horse.fire_ticks, 0);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, MobEvent::SunProtectionWear { .. }))
        );
    }));
}

#[test]
#[ignore = "daily"]
fn leather_body_armor_prevents_freezing() {
    assert!(with_test_world(&[], |w, types| {
        let mut horse = Mob::new(
            1,
            std::sync::Arc::new(types.types["minecraft:horse"].clone()),
            Vec3::ZERO,
            0.0,
        );
        assert!(can_freeze(&horse, w));
        horse
            .extra
            .set_body(Some("minecraft:leather_horse_armor".into()));
        assert!(!can_freeze(&horse, w));
        horse
            .extra
            .set_body(Some("minecraft:iron_horse_armor".into()));
        assert!(can_freeze(&horse, w));
    }));
}

/// What a mob holds and wears, by `EquipmentSlot`: the hand's item, the
/// worn armour's stack (a dyed piece keeps its colour), a horse's
/// armour in the body slot and its saddle, and nothing else.
#[test]
#[ignore = "daily"]
fn a_mobs_equipment_is_listed_by_slot() {
    assert!(
        with_test_world(&[], |_, types| {
            let mob = |name: &str| {
                Mob::new(
                    1,
                    std::sync::Arc::new(types.types[name].clone()),
                    Vec3::new(0.5, 64.0, 0.5),
                    0.0,
                )
            };
            let mut zombie = mob("minecraft:zombie");
            assert!(zombie.equipment_stacks().iter().all(Option::is_none));
            zombie
                .extra
                .set_main_hand(Some(std::sync::Arc::from("minecraft:iron_sword")));
            zombie.extra.set_slot_id(
                sunrise_items::equipment::FEET,
                Some(std::sync::Arc::from("minecraft:iron_boots")),
            );
            let worn = zombie.equipment_stacks();
            assert_eq!(
                worn[0].as_ref().unwrap().item.as_ref(),
                "minecraft:iron_sword"
            );
            assert_eq!(
                worn[2].as_ref().unwrap().item.as_ref(),
                "minecraft:iron_boots"
            );
            assert_eq!(worn.iter().flatten().count(), 2);
            let mut horse = mob("minecraft:horse");
            horse
                .extra
                .set_body(Some(std::sync::Arc::from("minecraft:iron_horse_armor")));
            horse.set_saddle(Some(crate::items::ItemStack::new("minecraft:saddle", 1)));
            let gear = horse.equipment_stacks();
            assert_eq!(
                gear[6].as_ref().unwrap().item.as_ref(),
                "minecraft:iron_horse_armor"
            );
            assert_eq!(gear[7].as_ref().unwrap().item.as_ref(), "minecraft:saddle");
            assert!(gear[5].is_none());
        }),
        "vanilla data is missing"
    );
}

/// `Entity.push(Entity)` returns at once for `isPassengerOfSameVehicle`
/// (the same `getRootVehicle`): a camel and the husk on its back, seated
/// half a block toward its front and so inside its box, never push each
/// other (#3199). The camel still pushes a mob that only overlaps it.
#[test]
#[ignore = "daily"]
fn a_camel_and_its_rider_never_push_each_other() {
    let mut test_level = crate::health::TestLevel::new(0);
    let level = &mut test_level.level();
    // The mobs the camel pushes, and its velocity after, with these mobs
    // around: a husk on its back, and a zombie standing in its back half.
    let mut push = |zombie_too: bool| {
        let mut out = None;
        let mut riders = Vec::new();
        assert!(
            with_test_world(&[], |_, types| {
                let mob = |id: u32, name: &str, at: Vec3| {
                    Mob::new(id, std::sync::Arc::new(types.types[name].clone()), at, 0.0)
                };
                let mut camel = mob(1, "minecraft:camel", Vec3::new(0.5, 64.0, 0.5));
                let mut husk = mob(2, "minecraft:husk", Vec3::new(0.5, 65.5, 1.0));
                camel.extra.rider = Some(husk.core.id);
                husk.extra.mount = Some(camel.core.id);
                riders.push(husk.seen(None, &crate::items::Items::empty()));
                if zombie_too {
                    riders.push(
                        mob(3, "minecraft:zombie", Vec3::new(0.5, 64.0, 0.0))
                            .seen(None, &crate::items::Items::empty()),
                    );
                }
                out = Some(camel);
            }),
            "vanilla data is missing"
        );
        let mut camel = out?;
        let mut events = Vec::new();
        assert!(
            with_test_world(&riders, |w, _| {
                push_entities(&mut camel, w, level, &mut events)
            }),
            "vanilla data is missing"
        );
        let pushed: Vec<u32> = events
            .iter()
            .filter_map(|e| match e {
                MobEvent::Push {
                    target: Who::Mob(id),
                    ..
                } => Some(*id),
                _ => None,
            })
            .collect();
        Some((pushed, camel.core.velocity))
    };
    let Some((pushed, velocity)) = push(false) else {
        return;
    };
    assert_eq!(pushed, Vec::<u32>::new(), "the camel pushes its own rider");
    assert_eq!(velocity, Vec3::ZERO, "its rider pushes the camel");
    let (pushed, _) = push(true).unwrap();
    assert_eq!(pushed, vec![3], "the camel pushes the zombie");
}

#[test]
#[ignore = "daily"]
fn sleeping_villager_vetoes_only_pushes_received_during_other_mobs_ticks() {
    let mut pair = None;
    let ran = with_test_world(&[], |_, types| {
        let make = |id, name: &str, x| {
            Mob::new(
                id,
                std::sync::Arc::new(types.types[name].clone()),
                Vec3::new(x, 64.0, 0.5),
                0.0,
            )
        };
        let mut villager = make(1, "minecraft:villager", 0.5);
        villager.extra.ints[1] = 1;
        pair = Some((villager, make(2, "minecraft:cow", 0.9)));
    });
    // Without the vanilla data under .local/sunrise-client the world
    // cannot be built: the test has nothing to check.
    assert!(ran, "vanilla data is missing");
    let Some((mut villager, mut cow)) = pair else {
        return;
    };
    let mut events = Vec::new();
    let ran = with_test_world(
        &[villager.seen(None, &crate::items::Items::empty())],
        |w, _| {
            push_entities(
                &mut cow,
                w,
                &mut crate::health::TestLevel::new(0).level(),
                &mut events,
            );
        },
    );
    // Without the vanilla data under .local/sunrise-client the world
    // cannot be built: the test has nothing to check.
    assert!(ran, "vanilla data is missing");
    assert!(events.is_empty());
    assert_eq!(cow.core.velocity, Vec3::ZERO);

    let ran = with_test_world(&[cow.seen(None, &crate::items::Items::empty())], |w, _| {
        push_entities(
            &mut villager,
            w,
            &mut crate::health::TestLevel::new(0).level(),
            &mut events,
        );
    });
    // Without the vanilla data under .local/sunrise-client the world
    // cannot be built: the test has nothing to check.
    assert!(ran, "vanilla data is missing");
    assert!(events.iter().any(|e| matches!(
        e,
        MobEvent::Push {
            target: Who::Mob(2),
            ..
        }
    )));
    assert!(villager.core.velocity.x < 0.0);
}

#[test]
#[ignore = "daily"]
fn sleeping_fox_vetoes_pushes_received_during_other_mobs_ticks() {
    let mut pair = None;
    let ran = with_test_world(&[], |_, types| {
        let make = |id, name: &str, x| {
            Mob::new(
                id,
                std::sync::Arc::new(types.types[name].clone()),
                Vec3::new(x, 64.0, 0.5),
                0.0,
            )
        };
        let mut fox = make(1, "minecraft:fox", 0.5);
        fox.extra.ints[0] |= super::super::fox::SLEEPING;
        pair = Some((fox, make(2, "minecraft:cow", 0.9)));
    });
    // Without the vanilla data under .local/sunrise-client the world
    // cannot be built: the test has nothing to check.
    assert!(ran, "vanilla data is missing");
    let Some((mut fox, mut cow)) = pair else {
        return;
    };
    let mut events = Vec::new();
    let ran = with_test_world(&[fox.seen(None, &crate::items::Items::empty())], |w, _| {
        push_entities(
            &mut cow,
            w,
            &mut crate::health::TestLevel::new(0).level(),
            &mut events,
        );
    });
    // Without the vanilla data under .local/sunrise-client the world
    // cannot be built: the test has nothing to check.
    assert!(ran, "vanilla data is missing");
    assert!(events.is_empty());
    assert_eq!(cow.core.velocity, Vec3::ZERO);

    fox.extra.ints[0] &= !super::super::fox::SLEEPING;
    let ran = with_test_world(&[fox.seen(None, &crate::items::Items::empty())], |w, _| {
        push_entities(
            &mut cow,
            w,
            &mut crate::health::TestLevel::new(0).level(),
            &mut events,
        );
    });
    // Without the vanilla data under .local/sunrise-client the world
    // cannot be built: the test has nothing to check.
    assert!(ran, "vanilla data is missing");
    assert!(events.iter().any(|e| matches!(
        e,
        MobEvent::Push {
            target: Who::Mob(1),
            ..
        }
    )));
}

#[test]
#[ignore = "daily"]
fn a_ridden_horse_is_not_pushed_but_still_pushes() {
    let mut test_level = crate::health::TestLevel::new(0);
    let level = &mut test_level.level();
    let pair = |ridden: bool| {
        let mut out = None;
        assert!(
            with_test_world(&[], |_, types| {
                let mob = |id: u32, name: &str, at: Vec3| {
                    Mob::new(id, std::sync::Arc::new(types.types[name].clone()), at, 0.0)
                };
                let mut horse = mob(1, "minecraft:horse", Vec3::new(0.5, 64.0, 0.5));
                if ridden {
                    horse.extra.rider = Some(3);
                }
                let cow = mob(2, "minecraft:cow", Vec3::new(1.4, 64.0, 0.5));
                out = Some((horse, cow));
            }),
            "vanilla data is missing"
        );
        out
    };
    let pushed = |events: &[MobEvent]| -> Vec<u32> {
        events
            .iter()
            .filter_map(|e| match e {
                MobEvent::Push {
                    target: Who::Mob(id),
                    ..
                } => Some(*id),
                _ => None,
            })
            .collect()
    };
    let Some((mut horse, cow)) = pair(true) else {
        return;
    };
    let mut events = Vec::new();
    assert!(
        with_test_world(&[cow.seen(None, &crate::items::Items::empty())], |w, _| {
            push_entities(&mut horse, w, level, &mut events)
        }),
        "vanilla data is missing"
    );
    assert_eq!(pushed(&events), vec![2], "the ridden horse pushes the cow");
    assert_eq!(
        horse.core.velocity,
        Vec3::ZERO,
        "the cow pushes the ridden horse"
    );

    let (horse, mut cow) = pair(true).unwrap();
    let mut events = Vec::new();
    assert!(
        with_test_world(
            &[horse.seen(None, &crate::items::Items::empty())],
            |w, _| push_entities(&mut cow, w, level, &mut events),
        ),
        "vanilla data is missing"
    );
    assert_eq!(
        pushed(&events),
        Vec::<u32>::new(),
        "the cow pushes the ridden horse"
    );
    assert_eq!(
        cow.core.velocity,
        Vec3::ZERO,
        "a ridden horse is not pushable"
    );

    let (horse, mut cow) = pair(false).unwrap();
    let mut events = Vec::new();
    assert!(
        with_test_world(
            &[horse.seen(None, &crate::items::Items::empty())],
            |w, _| push_entities(&mut cow, w, level, &mut events),
        ),
        "vanilla data is missing"
    );
    assert_eq!(
        pushed(&events),
        vec![1],
        "the cow pushes a horse nobody rides"
    );
}
