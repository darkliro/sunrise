#![cfg(test)]

#[cfg(test)]
mod tests {
    use mod_api::{EntityId, Hand};
    use sunrise_core::geometry::Vec3;
    use sunrise_gameplay::game::native_entity_refs::tests::with_resident_game;
    use sunrise_gameplay_common::game::held_items::HeldItemsGameExt1;
    use sunrise_gameplay_common::game::native_entity_refs_common::NativeEntityRefsCommonGameExt1;
    use sunrise_gameplay_common::game::native_living_blocking::NativeLivingBlockingGameExt1;
    use sunrise_items::items::ItemStack;
    use sunrise_sim::mobs::Mob;
    use sunrise_sim::store::{
        base::{DEFAULT_MAX_AIR, EntityBase},
        cold::ColdBase,
        key::EntityKey,
    };

    /// The live entity `id` names in this level.
    fn entity_key(
        lp: &sunrise_gameplay::game::server_side::ServerTurn,
        id: u32,
    ) -> Option<EntityKey> {
        lp.common
            .lv
            .store
            .by_id(EntityId::new(id)?)
            .and_then(|occupant| occupant.entity_key())
    }

    /// A raised shield blocks after vanilla's 5-tick delay (`block_delay_seconds` 0.25), in
    /// either hand, for the player as the damage path sees it and for a mob; a bow in use, an
    /// unraised shield and a lowered one don't.
    #[test]
    #[ignore = "daily"]
    fn a_raised_shield_blocks_after_its_delay_for_a_player_and_a_mob() {
        use sunrise_items::equipment::OFFHAND;
        with_resident_game(|game| {
            game.with_turn(|game, lp| {
                let player = bind_blocking_player(game, lp);
                let shield = ItemStack::new("minecraft:shield", 1);
                let delay = game.blocks_attacks(lp, &shield).unwrap().delay_seconds;
                assert_eq!(delay, 0.25, "vanilla's shield");

                for hand in [Hand::Main, Hand::Off] {
                    lp.common.pl.selected = 0;
                    (lp.common.pl.inventory[0], lp.common.pl.offhand) = match hand {
                        Hand::Main => (Some(shield.clone()), None),
                        Hand::Off => (None, Some(shield.clone())),
                    };
                    assert_eq!(
                        game.living_is_blocking(lp, player),
                        Some(false),
                        "not raised"
                    );
                    assert!(game.living_start_using_item(lp, player, hand));
                    for tick in 0..5 {
                        assert_eq!(
                            game.living_is_blocking(lp, player),
                            Some(false),
                            "{hand:?} {tick}"
                        );
                        game.tick_using_server(lp);
                    }
                    assert_eq!(game.living_is_blocking(lp, player), Some(true), "{hand:?}");
                    let hit = game.player_blocking(lp, None, "minecraft:mob_attack", false);
                    assert!(hit.is_some(), "the damage path blocks too");
                    assert!(game.living_release_using_item(lp, player));
                    assert_eq!(game.living_is_blocking(lp, player), Some(false), "lowered");
                }
                lp.common.pl.offhand = Some(ItemStack::new("minecraft:bow", 1));
                assert!(game.living_start_using_item(lp, player, Hand::Off));
                for _ in 0..10 {
                    game.tick_using_server(lp);
                }
                assert_eq!(
                    game.living_is_blocking(lp, player),
                    Some(false),
                    "a bow blocks nothing"
                );

                let kind = game
                    .res
                    .mob_types()
                    .get("minecraft:zombie")
                    .unwrap()
                    .clone();
                let mob = Mob::new(kind, 0.0);
                let base = EntityBase::new(
                    EntityId::new(12).unwrap(),
                    mob.kind.type_key,
                    [0, 0, 0, 12],
                    Vec3::ZERO,
                    DEFAULT_MAX_AIR,
                );
                game.admit_new_mob(lp, base, ColdBase::new(), mob);
                let zombie = game.living(lp, game.entity(lp, 12).unwrap()).unwrap();
                let mob = entity_key(lp, 12).unwrap();
                lp.common
                    .lv
                    .bodies
                    .mobs
                    .get_mut(mob)
                    .unwrap()
                    .extra
                    .set_slot_stack(OFFHAND, Some(shield));
                assert_eq!(game.living_is_blocking(lp, zombie), Some(false));
                assert!(game.living_start_using_item(lp, zombie, Hand::Off));
                lp.common
                    .lv
                    .bodies
                    .mobs
                    .get_mut(mob)
                    .unwrap()
                    .extra
                    .using_item = 5;
                assert_eq!(
                    game.living_is_blocking(lp, zombie),
                    Some(false),
                    "4 ticks of use"
                );
                lp.common
                    .lv
                    .bodies
                    .mobs
                    .get_mut(mob)
                    .unwrap()
                    .extra
                    .using_item = 6;
                assert_eq!(
                    game.living_is_blocking(lp, zombie),
                    Some(true),
                    "5 ticks of use"
                );
                assert!(game.living_release_using_item(lp, zombie));
                assert_eq!(game.living_is_blocking(lp, zombie), Some(false));
            });
        });
    }

    use sunrise_gameplay::game::{
        ServerGame,
        server_side::{ServerAt, ServerAtRef, ServerTurn},
    };
    use sunrise_gameplay_common::game::commands_common::Target;
    fn admit_mob(game: &mut ServerGame<'_>, lp: &mut ServerTurn, id: u32, mob: Mob, pos: Vec3) {
        let base = EntityBase::new(
            EntityId::new(id).unwrap(),
            mob.kind.type_key,
            [0, 0, 0, id as i32],
            pos,
            DEFAULT_MAX_AIR,
        );
        game.admit_new_mob(lp, base, ColdBase::new(), mob);
    }
    fn admit_shot(
        game: &mut ServerGame<'_>,
        lp: &mut ServerTurn,
        id: u32,
        shot: sunrise_sim::projectiles::Projectile,
    ) {
        let kind = mod_api::__private::resolved_entity_type_key(shot.entity_type()).unwrap();
        let base = EntityBase::new(
            EntityId::new(id).unwrap(),
            kind,
            [0, 0, 0, id as i32],
            shot.previous,
            DEFAULT_MAX_AIR,
        );
        sunrise_gameplay::game::server_side::entity_io::admit_loaded_body(
            game,
            lp,
            base,
            ColdBase::new(),
            shot.bounds_at(shot.previous),
            sunrise_sim::store::entity_store::FamilyBody::for_kind(kind),
            &[],
            true,
            move |bodies, key| {
                bodies.projectiles.insert(key, shot);
            },
        )
        .unwrap();
    }
    /// Boot a server game from `prepared_test_root` with ticking origin columns.
    fn with_prepared_resident_game(
        test: impl FnOnce(&mut sunrise_gameplay::game::ServerGame<'_>, &mut ServerTurn),
    ) {
        let root = crate::prepared_test_root::prepared_root(&[]);
        sunrise_gameplay::game::native_entity_refs::tests::with_game_at(root, |game| {
            game.with_turn(|game,lp| {
            sunrise_gameplay::game::native_entity_refs::tests::prepare_entity_ticking_neighborhood(
                game,lp,
                sunrise_core::position::ChunkPos::new(0, 0),
            );
            test(game,lp);
        })
        });
    }

    fn bind_blocking_player(game: &mut ServerGame<'_>, lp: &mut ServerTurn) -> mod_api::LivingRef {
        use sunrise_gameplay::game::native_entity_refs::tests::{bind_local_player, resolve_parts};
        use sunrise_sim::motion::PlayerMotion;

        resolve_parts(game, lp).unwrap();
        game.hold_console_body(lp, Box::new(PlayerMotion::new(game.motion, Vec3::ZERO)));
        bind_local_player(game, lp, 20, 123);
        game.server_set_acting_use(lp, true);
        game.living(lp, game.entity(lp, 20).unwrap()).unwrap()
    }

    /// Raise the offhand shield for a player at the origin facing +z.
    fn raised_shield(game: &mut ServerGame<'_>, lp: &mut ServerTurn) -> mod_api::LivingRef {
        let player = bind_blocking_player(game, lp);
        lp.common.pl.selected = 0;
        lp.common.pl.inventory[0] = None;
        lp.common.pl.offhand = Some(ItemStack::new("minecraft:shield", 1));
        assert!(game.living_start_using_item(lp, player, Hand::Off));
        for _ in 0..5 {
            game.tick_using_server(lp);
        }
        assert_eq!(game.living_is_blocking(lp, player), Some(true));
        player
    }

    /// Preview mirrors `applyItemBlocking` + `resolveBlockedDamage` and distinguishes skipped hits from zero reduction.
    #[test]
    #[ignore = "daily"]
    fn resolve_blocked_damage_is_the_hit_s_own_resolution() {
        use mod_api::BlockedHit;
        with_prepared_resident_game(|game, lp| {
            let player = raised_shield(game, lp);
            let front = Some([0.0, 0.0, 3.0]);
            assert_eq!(
                player.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:mob_attack",
                    10.0,
                    None,
                    front
                ),
                Some(BlockedHit::new(10.0, 0.0, 11))
            );
            assert_eq!(
                player.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:mob_attack",
                    2.0,
                    None,
                    front
                ),
                Some(BlockedHit::new(2.0, 0.0, 0))
            );
            let behind = Some([0.0, 0.0, -3.0]);
            let nothing = Some(BlockedHit::new(0.0, 10.0, 0));
            assert_eq!(
                player.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:mob_attack",
                    10.0,
                    None,
                    behind
                ),
                nothing,
                "a hit from behind reaches hurtBlockingItem with zero reduction"
            );
            assert_eq!(
                player.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:mob_attack",
                    10.0,
                    None,
                    None
                ),
                nothing,
                "a source with no position reaches hurtBlockingItem with zero reduction"
            );
            // Nonpositive, non-finite, and bypassed hits skip the item before wear.
            for damage in [0.0, -4.0, f32::NAN, f32::INFINITY] {
                assert_eq!(
                    player.resolve_blocked_damage(
                        &ServerAtRef { g: game, lp },
                        "minecraft:mob_attack",
                        damage,
                        None,
                        front
                    ),
                    None,
                    "nonpositive or non-finite damage {damage}"
                );
            }
            assert_eq!(
                player.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:out_of_world",
                    10.0,
                    None,
                    front
                ),
                None,
                "a bypassed damage type skips the item"
            );
            // Custom item that wears even at zero reduction separates skipped hits from reached zero-reduction hits.
            let mut custom = ItemStack::new("minecraft:shield", 1);
            let component = serde_json::json!({
                "block_delay_seconds": 0.0,
                "damage_reductions": [{"horizontal_blocking_angle": 90.0, "base": 0.0, "factor": 1.0}],
                "item_damage": {"threshold": 0.0, "base": 1.0, "factor": 0.0},
                "bypassed_by": "#minecraft:bypasses_shield",
            });
            custom.data_mut().set_other(
                "minecraft:blocks_attacks",
                Some(sunrise_game_data::scoreboard::json_to_tag(&component)),
            );
            lp.common.pl.offhand = Some(custom);
            assert_eq!(
                player.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:mob_attack",
                    10.0,
                    None,
                    behind
                ),
                Some(BlockedHit::new(0.0, 10.0, 1)),
                "reached hit from behind still predicts component wear"
            );
            assert_eq!(
                player.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:out_of_world",
                    10.0,
                    None,
                    front
                ),
                None,
                "bypassed hit never predicts wear"
            );
            assert_eq!(
                lp.common.pl.offhand.as_ref().unwrap().damage,
                0,
                "a read only"
            );
            assert!(game.living_release_using_item(lp, player));
            assert_eq!(
                player.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:mob_attack",
                    10.0,
                    None,
                    front
                ),
                None,
                "a lowered shield"
            );
        });
    }

    /// `BlocksAttacks.hurtBlockingItem` applies explicit wear, zero wear, negative-sentinel recompute, break, and matches live full-block hurt.
    #[test]
    #[ignore = "daily"]
    fn hurt_blocking_item_charges_the_predicted_wear_once() {
        use sunrise_core::geometry::Vec3;
        use sunrise_sim::mobs::Mob;
        with_prepared_resident_game(|game, lp| {
            let player = raised_shield(game, lp);
            let front = Some([0.0, 0.0, 3.0]);
            let predicted = player
                .resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:mob_attack",
                    10.0,
                    None,
                    front,
                )
                .unwrap();
            assert_eq!(predicted.shield_damage, 11);
            let health = player.health(&ServerAtRef { g: game, lp }).unwrap();
            assert!(player.hurt_blocking_item(
                &mut ServerAt { g: game, lp },
                predicted.blocked,
                predicted.shield_damage
            ));
            assert_eq!(lp.common.pl.offhand.as_ref().unwrap().damage, 11);
            assert_eq!(lp.common.pl.stats.get("used", "minecraft:shield"), 1);
            assert_eq!(
                player.health(&ServerAtRef { g: game, lp }),
                Some(health),
                "a wear deals no damage"
            );

            // Zero `shield_damage` counts `ITEM_USED` without recomputing `ItemDamageFunction`.
            assert!(player.hurt_blocking_item(&mut ServerAt { g: game, lp }, 10.0, 0));
            assert_eq!(lp.common.pl.offhand.as_ref().unwrap().damage, 11);
            assert_eq!(lp.common.pl.stats.get("used", "minecraft:shield"), 2);

            // Negative `shield_damage` recomputes `ItemDamageFunction` from `blocked`.
            assert!(player.hurt_blocking_item(&mut ServerAt { g: game, lp }, 10.0, -1));
            assert_eq!(lp.common.pl.offhand.as_ref().unwrap().damage, 22);
            assert_eq!(lp.common.pl.stats.get("used", "minecraft:shield"), 3);

            // Creative counts the use and wears nothing.
            lp.common.pl.creative = true;
            assert!(player.hurt_blocking_item(&mut ServerAt { g: game, lp }, 10.0, 11));
            lp.common.pl.creative = false;
            assert_eq!(lp.common.pl.offhand.as_ref().unwrap().damage, 22);
            assert_eq!(lp.common.pl.stats.get("used", "minecraft:shield"), 4);

            // The hit's own `applyItemBlocking` wears the same amount and returns `false` on a full block.
            let kind = game
                .res
                .mob_types()
                .get("minecraft:zombie")
                .unwrap()
                .clone();
            admit_mob(game, lp, 12, Mob::new(kind, 0.0), Vec3::new(0.0, 0.0, 3.0));
            let zombie = game.entity(lp, 12).unwrap();
            assert_eq!(
                player.entity().hurt(
                    &mut ServerAt { g: game, lp },
                    "minecraft:mob_attack",
                    10.0,
                    Some(zombie),
                    None
                ),
                Some(false)
            );
            assert_eq!(lp.common.pl.offhand.as_ref().unwrap().damage, 33);
            assert_eq!(
                player.health(&ServerAtRef { g: game, lp }),
                Some(health),
                "the shield took it all"
            );

            // Breaking the raised shield clears active use and empties the hand.
            let max_damage = game.res.items().get("minecraft:shield").unwrap().max_damage;
            lp.common.pl.offhand.as_mut().unwrap().damage = max_damage - 1;
            assert!(player.hurt_blocking_item(&mut ServerAt { g: game, lp }, 1.0, 1));
            assert!(lp.common.pl.offhand.is_none());
            assert_eq!(game.living_is_blocking(lp, player), Some(false));
        });
    }

    /// Preview and wear use the same authoritative yaw as live blocking for both a rotated local player and an inactive LAN guest.
    #[test]
    #[ignore = "daily"]
    fn resolve_and_wear_match_yaw_for_rotated_local_player_and_lan_guest() {
        use mod_api::BlockedHit;
        use std::sync::{
            Arc,
            atomic::{AtomicI32, AtomicUsize},
        };
        use sunrise_protocol::packets::configuration::ClientInformation;
        use sunrise_sim::lan::{Joined, NetConfig, PlayerSender, guest::Guest, hub::HubConfig};
        with_prepared_resident_game(|game, lp| {
            let player = raised_shield(game, lp);
            // Turn the local player to face -z (yaw 180) with no backing guest record.
            lp.common.pl.yaw = 180.0;
            let pos_z = Some([0.0, 0.0, 3.0]);
            let neg_z = Some([0.0, 0.0, -3.0]);
            assert_eq!(
                player.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:mob_attack",
                    10.0,
                    None,
                    pos_z
                ),
                Some(BlockedHit::new(0.0, 10.0, 0)),
                "+z is behind a local player facing yaw 180"
            );
            assert_eq!(
                player.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:mob_attack",
                    10.0,
                    None,
                    neg_z
                ),
                Some(BlockedHit::new(10.0, 0.0, 11)),
                "-z is in front of a local player facing yaw 180"
            );

            // Verify live hurt matches the rotated local player's preview on -z.
            let kind = game
                .res
                .mob_types()
                .get("minecraft:zombie")
                .unwrap()
                .clone();
            admit_mob(game, lp, 30, Mob::new(kind, 0.0), Vec3::new(0.0, 0.0, -3.0));
            let front_zombie = game.entity(lp, 30).unwrap();
            let health = player.health(&ServerAtRef { g: game, lp }).unwrap();
            assert_eq!(
                player.entity().hurt(
                    &mut ServerAt { g: game, lp },
                    "minecraft:mob_attack",
                    10.0,
                    Some(front_zombie),
                    None
                ),
                Some(false)
            );
            assert_eq!(player.health(&ServerAtRef { g: game, lp }), Some(health));
            assert_eq!(lp.common.pl.offhand.as_ref().unwrap().damage, 11);

            // Add an inactive LAN guest facing -x (`yaw = 90.0`) with divergent `head_yaw = 0.0`.
            game.lan_host(
                lp,
                sunrise_gameplay::game::server_side::lan::LanSettings {
                    port: 0,
                    guest_commands: false,
                    force_game_mode: false,
                },
                NetConfig {
                    listen: false,
                    announce: false,
                    ..NetConfig::lan(0, String::new(), 2)
                },
                HubConfig {
                    default_game_mode: 0,
                    guest_commands: false,
                    force_game_mode: false,
                    hardcore: false,
                    view_distance: 2,
                    simulation_distance: 2,
                    allow_flight: true,
                    seed: 0,
                    max_players: 2,
                    integrated: true,
                    levels: game.server.level_shapes.clone(),
                    level_seeds: game.server.levels.0.runtime.seeds(),
                },
            )
            .unwrap();
            let (tx, _rx) = std::sync::mpsc::channel();
            let key = sunrise_sim::lan::PlayerSlab::allocate(
                &mut game.server.players,
                sunrise_sim::lan::ActorIdentity {
                    conn: 42,
                    uuid: 4242,
                    entity_id: 42,
                    fake: false,
                    name: "shield_guest".into(),
                },
            )
            .unwrap();
            game.server
                .players
                .get_mut(key)
                .unwrap()
                .body_parts()
                .seed([0.0; 3]);
            let mut guest_record = Guest::new(
                key,
                Joined {
                    conn: 42,
                    uuid: 4242,
                    name: "shield_guest".into(),
                    properties: Vec::new(),
                    info: ClientInformation::new(8),
                    brand: String::new(),
                    sender: PlayerSender::new(tx, Arc::new(AtomicUsize::new(0))),
                    latency: Arc::new(AtomicI32::new(0)),
                    peer: "127.0.0.1:1"
                        .parse::<std::net::SocketAddr>()
                        .unwrap()
                        .into(),
                    expected: false,
                },
                42,
                [0.0, 0.0, 0.0],
                10,
            );
            guest_record.placed = true;
            guest_record.dimension = lp.common.lv.dim().id().to_owned();
            game.server
                .lan
                .as_mut()
                .unwrap()
                .hub
                .guests
                .push(guest_record, &mut game.server.players);
            game.for_player(lp, Target::Guest(42), |_, lp| {
                lp.common.pl.selected = 0;
                lp.common.pl.inventory[0] = None;
                lp.common.pl.offhand = Some(ItemStack::new("minecraft:shield", 1));
            })
            .unwrap();
            let guest = game.living(lp, game.entity(lp, 42).unwrap()).unwrap();
            assert!(game.living_start_using_item(lp, guest, Hand::Off));
            game.for_player(lp, Target::Guest(42), |game, lp| {
                for _ in 0..5 {
                    game.tick_using_server(lp);
                }
            })
            .unwrap();
            assert_eq!(game.living_is_blocking(lp, guest), Some(true));

            // Keep `head_yaw` divergent from `yaw` to prove preview uses `Guest.yaw` like `turns_server`.
            let body = game.server.players.get_mut(key).unwrap().body_parts();
            *body.yaw = 90.0;
            body.presence.head_yaw = 0.0;
            let neg_x = Some([-3.0, 0.0, 0.0]);
            assert_eq!(
                guest.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:mob_attack",
                    10.0,
                    None,
                    neg_x
                ),
                Some(BlockedHit::new(10.0, 0.0, 11)),
                "-x is in front of a guest facing yaw 90"
            );
            assert_eq!(
                guest.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:mob_attack",
                    10.0,
                    None,
                    pos_z
                ),
                Some(BlockedHit::new(10.0, 0.0, 11)),
                "+z is exactly on the inclusive 90-degree edge of the guest's shield"
            );
            let behind_guest = Some([3.0, 0.0, 3.0]);
            assert_eq!(
                guest.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:mob_attack",
                    10.0,
                    None,
                    behind_guest
                ),
                Some(BlockedHit::new(0.0, 10.0, 0)),
                "+x/+z is behind yaw 90 but in front of head_yaw 0"
            );

            // Guest wear resolves the raised item inside `for_player` and charges the guest's shield.
            assert!(guest.hurt_blocking_item(&mut ServerAt { g: game, lp }, 10.0, 11));
            let guest_damage = game
                .for_player(lp, Target::Guest(42), |_, lp| {
                    lp.common.pl.offhand.as_ref().unwrap().damage
                })
                .unwrap();
            assert_eq!(guest_damage, 11);

            // Replacing the guest's offhand with a non-blocking stack stops wear inside `for_player`.
            game.for_player(lp, Target::Guest(42), |_, lp| {
                lp.common.pl.offhand = Some(ItemStack::new("minecraft:stone", 1));
            })
            .unwrap();
            assert!(!guest.hurt_blocking_item(&mut ServerAt { g: game, lp }, 10.0, 11));
        });
    }

    /// Direct entity validation checks epoch/residency, signed pierce on arrows and tridents, `EntityRef::hurt` piercing parity, and player-only mob wear.
    #[test]
    #[ignore = "daily"]
    fn resolve_blocked_damage_validates_direct_arrow_and_mob_wear_is_player_only() {
        use mod_api::{BlockedHit, EntityRef, WorldEpoch};
        use sunrise_items::equipment::OFFHAND;
        use sunrise_sim::projectiles::{Projectile, ProjectileKind};
        with_prepared_resident_game(|game, lp| {
            let player = raised_shield(game, lp);
            let front = Some([0.0, 0.0, 3.0]);

            // Live piercing arrow (pierce = 1) skips blocking in both preview and `EntityRef::hurt`.
            let mut piercing_arrow = Projectile::new(
                ProjectileKind::Arrow {
                    base_damage: 2.0,
                    critical: false,
                    effect: None,
                },
                Vec3::new(0.0, 0.0, 3.0),
                None,
            );
            piercing_arrow.arrow.as_mut().unwrap().pierce = 1;
            admit_shot(game, lp, 51, piercing_arrow);
            let piercing_arrow_ref = game.entity(lp, 51).unwrap();
            assert_eq!(
                player.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:arrow",
                    10.0,
                    Some(piercing_arrow_ref),
                    front,
                ),
                None,
                "a piercing arrow skips the blocking item"
            );

            // Stale `EntityRef` carrying the live piercing arrow's reused numeric ID must be ignored.
            let stale_reused = EntityRef::new(
                WorldEpoch::new(piercing_arrow_ref.epoch().get().wrapping_add(1)),
                piercing_arrow_ref.id(),
                piercing_arrow_ref.incarnation(),
            );
            assert_eq!(
                player.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:arrow",
                    10.0,
                    Some(stale_reused),
                    front,
                ),
                Some(BlockedHit::new(10.0, 0.0, 11)),
                "a stale handle with a reused piercing arrow ID does not pierce"
            );

            // `EntityRef::hurt` forwards piercing arrows just as preview predicts.
            let health_before = player.health(&ServerAtRef { g: game, lp }).unwrap();
            assert_eq!(
                player.entity().hurt(
                    &mut ServerAt { g: game, lp },
                    "minecraft:arrow",
                    4.0,
                    Some(piercing_arrow_ref),
                    None,
                ),
                Some(true)
            );
            assert!(player.health(&ServerAtRef { g: game, lp }).unwrap() < health_before);
            assert_eq!(lp.common.pl.offhand.as_ref().unwrap().damage, 0);

            // Negative signed pierce byte (`-1i8 as u8 == 255`) does not pierce.
            let mut neg_pierce_arrow = Projectile::new(
                ProjectileKind::Arrow {
                    base_damage: 2.0,
                    critical: false,
                    effect: None,
                },
                Vec3::new(0.0, 0.0, 3.0),
                None,
            );
            neg_pierce_arrow.arrow.as_mut().unwrap().pierce = (-1_i8) as u8;
            admit_shot(game, lp, 52, neg_pierce_arrow);

            // A trident carries the signed AbstractArrow pierce level on its store body.
            use sunrise_sim::store::entity_store::{FamilyBody, TridentBody};
            let at = Vec3::new(0.0, 0.0, 3.0);
            let trident = sunrise_sim::thrown_trident::ThrownTrident::remote(at, 0.0, 0.0);
            let kind = mod_api::__private::resolved_entity_type_key("minecraft:trident").unwrap();
            let base = EntityBase::new(
                EntityId::new(53).unwrap(),
                kind,
                [0, 0, 0, 53],
                at,
                DEFAULT_MAX_AIR,
            );
            sunrise_gameplay::game::server_side::entity_io::admit_loaded_body(
                game,
                lp,
                base,
                ColdBase::new(),
                trident.bounds_at(at),
                FamilyBody::Trident(TridentBody::new().with_pierce_level(1)),
                &[],
                true,
                move |bodies, key| {
                    bodies.tridents.insert(key, trident);
                },
            )
            .expect("the trident is admitted");

            let neg_arrow_ref = game.entity(lp, 52).unwrap();
            let trident_ref = game.entity(lp, 53).unwrap();
            assert_eq!(
                player.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:arrow",
                    10.0,
                    Some(neg_arrow_ref),
                    front,
                ),
                Some(BlockedHit::new(10.0, 0.0, 11)),
                "negative signed pierce level does not pierce"
            );
            assert_eq!(
                player.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:trident",
                    10.0,
                    Some(trident_ref),
                    front,
                ),
                None,
                "a piercing AbstractArrow trident skips the blocking item"
            );

            // Vanilla `BlocksAttacks.hurtBlockingItem` is player-only: mobs block by `head_yaw` with 0 wear and never take wear or negative repair.
            let kind = game
                .res
                .mob_types()
                .get("minecraft:zombie")
                .unwrap()
                .clone();
            let mut mob = Mob::new(kind, 0.0);
            mob.head_yaw = 180.0;
            let mut mob_shield = ItemStack::new("minecraft:shield", 1);
            mob_shield.damage = 10;
            mob.extra.set_slot_stack(OFFHAND, Some(mob_shield));
            admit_mob(game, lp, 60, mob, Vec3::ZERO);
            let zombie = game.living(lp, game.entity(lp, 60).unwrap()).unwrap();
            assert!(game.living_start_using_item(lp, zombie, Hand::Off));
            let mob_index = entity_key(lp, 60).unwrap();
            lp.common
                .lv
                .bodies
                .mobs
                .get_mut(mob_index)
                .unwrap()
                .extra
                .using_item = 6;
            assert_eq!(game.living_is_blocking(lp, zombie), Some(true));
            assert_eq!(
                zombie.resolve_blocked_damage(
                    &ServerAtRef { g: game, lp },
                    "minecraft:mob_attack",
                    10.0,
                    None,
                    Some([0.0, 0.0, -3.0]),
                ),
                Some(BlockedHit::new(10.0, 0.0, 0)),
                "mob preview uses head_yaw and reports 0 player-only wear"
            );
            assert!(!zombie.hurt_blocking_item(&mut ServerAt { g: game, lp }, 10.0, 11));
            assert!(!zombie.hurt_blocking_item(&mut ServerAt { g: game, lp }, 10.0, -5));
            assert_eq!(
                lp.common
                    .lv
                    .bodies
                    .mobs
                    .get(mob_index)
                    .unwrap()
                    .extra
                    .slot_stack(OFFHAND)
                    .unwrap()
                    .damage,
                10,
                "mob shield is neither damaged nor repaired"
            );
        });
    }
}
