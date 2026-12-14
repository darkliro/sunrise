//! Lot 3a emission tests: one engine-driven path per SDK event, with the cancellation
//! semantics the engine actually gives each one.
use std::sync::{Arc, Mutex};

use sunrise_plugin_sdk::event::{Cancellable, EventPriority};
use sunrise_plugin_sdk::events::entity::{
    CreatureSpawnEvent, EntityChangeBlockEvent, EntityDamageByBlockEvent,
    EntityDamageByEntityEvent, EntityExplodeEvent, EntityPickupItemEvent, FoodLevelChangeEvent,
    ProjectileLaunchEvent,
};
use sunrise_plugin_sdk::events::misc::{HangingBreakEvent, HangingPlaceEvent};
use sunrise_plugin_sdk::events::player::{
    PlayerDeathEvent, PlayerInteractEntityEvent, PlayerQuitEvent, PlayerTakeLecternBookEvent,
    PluginMessageEvent,
};
use sunrise_plugin_sdk::manager::{Plugin, PluginContext};
use sunrise_plugin_sdk::plugin::PluginMeta;
use sunrise_plugin_sdk::prelude::SdkResult;

use crate::game::ServerGame;
use crate::game::native_guest_turn_tests::{with_guests, with_resident_guests};
use sunrise_gameplay_common::game::tables::WorldTablesExt as _;

/// What one run of the recorder heard and which event prefixes it must cancel.
#[derive(Default)]
struct Control {
    seen: Mutex<Vec<String>>,
    cancels: Mutex<Vec<String>>,
}

impl Control {
    fn push(&self, line: String) {
        self.seen.lock().unwrap().push(line);
    }

    fn cancels(&self, prefix: &str) -> bool {
        self.cancels.lock().unwrap().iter().any(|key| key == prefix)
    }

    fn cancel(&self, prefix: &str) {
        self.cancels.lock().unwrap().push(prefix.to_owned());
    }

    fn lines(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

fn maybe_cancel<E: Cancellable>(event: &mut E, control: &Control, prefix: &str) {
    if control.cancels(prefix) {
        event.set_cancelled(true);
    }
}

struct Recorder {
    meta: PluginMeta,
    control: Arc<Control>,
}

impl Plugin for Recorder {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let c = Arc::clone(&self.control);
        ctx.subscribe::<PlayerQuitEvent>(EventPriority::Normal, move |event, _server| {
            c.push(format!("quit:{}", event.player.as_u128()));
        });

        let c = Arc::clone(&self.control);
        ctx.subscribe::<PlayerInteractEntityEvent>(EventPriority::Normal, move |event, _server| {
            c.push(format!(
                "interact_entity:{}:{}:{:?}",
                event.player.as_u128(),
                event.entity.as_u64(),
                event.hand
            ));
            maybe_cancel(event, &c, "interact_entity");
        });

        let c = Arc::clone(&self.control);
        ctx.subscribe::<PlayerTakeLecternBookEvent>(
            EventPriority::Normal,
            move |event, _server| {
                c.push(format!(
                    "lectern:{}:{}:{}:{}:{}:{}",
                    event.player.as_u128(),
                    event.pos.x,
                    event.pos.y,
                    event.pos.z,
                    event.book.material,
                    event.book.amount
                ));
                maybe_cancel(event, &c, "lectern");
            },
        );

        let c = Arc::clone(&self.control);
        ctx.subscribe::<PluginMessageEvent>(EventPriority::Normal, move |event, _server| {
            c.push(format!(
                "plugin_message:{}:{}:{:?}",
                event.player.as_u128(),
                event.channel,
                event.data
            ));
        });

        let c = Arc::clone(&self.control);
        ctx.subscribe::<EntityPickupItemEvent>(EventPriority::Normal, move |event, _server| {
            c.push(format!(
                "pickup:{}:{}:{}:{}",
                event.entity_id.as_u64(),
                event.item_entity_id.as_u64(),
                event.item.material,
                event.item.amount
            ));
            maybe_cancel(event, &c, "pickup");
        });

        let c = Arc::clone(&self.control);
        ctx.subscribe::<FoodLevelChangeEvent>(EventPriority::Normal, move |event, _server| {
            c.push(format!(
                "food:{}:{}:{:?}",
                event.entity_id.as_u64(),
                event.food_level,
                event
                    .item
                    .as_ref()
                    .map(|i| (i.material.to_string(), i.amount))
            ));
            maybe_cancel(event, &c, "food");
        });

        let c = Arc::clone(&self.control);
        ctx.subscribe::<ProjectileLaunchEvent>(EventPriority::Normal, move |event, _server| {
            c.push(format!(
                "launch:{}:{:?}:{}:{}:{}",
                event.entity_id.as_u64(),
                event.shooter.map(|s| s.as_u64()),
                event.velocity.x,
                event.velocity.y,
                event.velocity.z
            ));
            maybe_cancel(event, &c, "launch");
        });

        let c = Arc::clone(&self.control);
        ctx.subscribe::<EntityExplodeEvent>(EventPriority::Normal, move |event, _server| {
            c.push(format!(
                "explode:{}:{}",
                event.entity_id.as_u64(),
                event.blocks.len()
            ));
            maybe_cancel(event, &c, "explode");
        });

        let c = Arc::clone(&self.control);
        ctx.subscribe::<PlayerDeathEvent>(EventPriority::Normal, move |event, _server| {
            c.push(format!(
                "death:{}:{}:{}:{}",
                event.player.as_u128(),
                event.drops.len(),
                event.keep_inventory,
                event.dropped_exp
            ));
            maybe_cancel(event, &c, "death");
        });

        let c = Arc::clone(&self.control);
        ctx.subscribe::<EntityDamageByEntityEvent>(EventPriority::Normal, move |event, _server| {
            c.push(format!(
                "damage_entity:{}:{}:{}:{:?}",
                event.entity_id.as_u64(),
                event.damager_id.as_u64(),
                event.damage,
                event.cause
            ));
            maybe_cancel(event, &c, "damage_entity");
        });

        let c = Arc::clone(&self.control);
        ctx.subscribe::<EntityDamageByBlockEvent>(EventPriority::Normal, move |event, _server| {
            c.push(format!(
                "damage_block:{}:{:?}:{}",
                event.entity_id.as_u64(),
                event.damager_block,
                event.damage
            ));
            maybe_cancel(event, &c, "damage_block");
        });

        let c = Arc::clone(&self.control);
        ctx.subscribe::<EntityChangeBlockEvent>(EventPriority::Normal, move |event, _server| {
            c.push(format!(
                "change_block:{}:{}:{}:{}:{}",
                event.entity_id.as_u64(),
                event.pos.x,
                event.pos.y,
                event.pos.z,
                event.to.material
            ));
            maybe_cancel(event, &c, "change_block");
        });

        let c = Arc::clone(&self.control);
        ctx.subscribe::<CreatureSpawnEvent>(EventPriority::Normal, move |event, _server| {
            c.push(format!(
                "spawn:{}:{}:{:?}",
                event.entity_id.as_u64(),
                event.entity_type,
                event.spawn_reason
            ));
            maybe_cancel(event, &c, "spawn");
        });

        let c = Arc::clone(&self.control);
        ctx.subscribe::<HangingPlaceEvent>(EventPriority::Normal, move |event, _server| {
            c.push(format!(
                "hang_place:{}:{:?}:{}:{}:{}",
                event.entity.as_u64(),
                event.player.map(|p| p.as_u128()),
                event.block.x,
                event.block.y,
                event.block.z
            ));
            maybe_cancel(event, &c, "hang_place");
        });

        let c = Arc::clone(&self.control);
        ctx.subscribe::<HangingBreakEvent>(EventPriority::Normal, move |event, _server| {
            c.push(format!(
                "hang_break:{}:{:?}:{:?}",
                event.entity.as_u64(),
                event.cause,
                event.remover.map(|r| r.as_u64())
            ));
            maybe_cancel(event, &c, "hang_break");
        });

        let c = Arc::clone(&self.control);
        ctx.subscribe::<sunrise_plugin_sdk::events::block::BlockDispenseEvent>(
            EventPriority::Normal,
            move |event, _server| {
                c.push(format!(
                    "dispense:{}:{}:{}:{}",
                    event.pos.x, event.pos.y, event.pos.z, event.item.material
                ));
                maybe_cancel(event, &c, "dispense");
            },
        );

        let c = Arc::clone(&self.control);
        ctx.subscribe::<sunrise_plugin_sdk::events::block::CampfireStartEvent>(
            EventPriority::Normal,
            move |event, _server| {
                c.push(format!(
                    "campfire:{}:{}:{}:{}:{:?}",
                    event.pos.x,
                    event.pos.y,
                    event.pos.z,
                    event.source.material,
                    event.player.map(|p| p.as_u128())
                ));
                maybe_cancel(event, &c, "campfire");
            },
        );

        let c = Arc::clone(&self.control);
        ctx.subscribe::<sunrise_plugin_sdk::events::player::PlayerBucketEmptyEvent>(
            EventPriority::Normal,
            move |event, _server| {
                c.push(format!(
                    "bucket_empty:{}:{}:{}:{}:{}",
                    event.player.as_u128(),
                    event.block.x,
                    event.block.y,
                    event.block.z,
                    event.bucket.material
                ));
                maybe_cancel(event, &c, "bucket_empty");
            },
        );

        let c = Arc::clone(&self.control);
        ctx.subscribe::<sunrise_plugin_sdk::events::player::PlayerBucketFillEvent>(
            EventPriority::Normal,
            move |event, _server| {
                c.push(format!(
                    "bucket_fill:{}:{}:{}:{}:{}",
                    event.player.as_u128(),
                    event.block.x,
                    event.block.y,
                    event.block.z,
                    event.bucket.material
                ));
                maybe_cancel(event, &c, "bucket_fill");
            },
        );

        let c = Arc::clone(&self.control);
        ctx.subscribe_level::<sunrise_plugin_sdk::events::block::BlockPistonExtendEvent>(
            EventPriority::Normal,
            move |event, level| {
                let blocks: Vec<(i32, i32, i32)> = event
                    .blocks
                    .iter()
                    .map(|pos| (pos.x, pos.y, pos.z))
                    .collect();
                c.push(format!(
                    "piston:{}:{}:{}:{:?}:{}:{blocks:?}",
                    event.pos.x, event.pos.y, event.pos.z, event.direction, event.is_sticky
                ));
                c.push(format!("piston_world:{}:{}", event.world, level.world_id()));
                if c.cancels("piston") {
                    event.set_cancelled(true);
                }
            },
        );

        let c = Arc::clone(&self.control);
        ctx.subscribe_level::<sunrise_plugin_sdk::events::block::BlockPistonRetractEvent>(
            EventPriority::Normal,
            move |event, level| {
                let blocks: Vec<(i32, i32, i32)> = event
                    .blocks
                    .iter()
                    .map(|pos| (pos.x, pos.y, pos.z))
                    .collect();
                c.push(format!(
                    "piston_retract:{}:{}:{}:{:?}:{}:{blocks:?}",
                    event.pos.x, event.pos.y, event.pos.z, event.direction, event.is_sticky
                ));
                c.push(format!(
                    "piston_retract_world:{}:{}",
                    event.world,
                    level.world_id()
                ));
                if c.cancels("piston_retract") {
                    event.set_cancelled(true);
                }
            },
        );

        let c = Arc::clone(&self.control);
        ctx.subscribe::<sunrise_plugin_sdk::events::block::BlockFertilizeEvent>(
            EventPriority::Normal,
            move |event, _server| {
                c.push(format!(
                    "fertilize:{}:{}:{}:{}:{}:{}",
                    event.world,
                    event.pos.x,
                    event.pos.y,
                    event.pos.z,
                    event.block.material,
                    event.blocks.len()
                ));
                maybe_cancel(event, &c, "fertilize");
            },
        );

        let c = Arc::clone(&self.control);
        ctx.subscribe::<sunrise_plugin_sdk::events::world::PortalCreateEvent>(
            EventPriority::Normal,
            move |event, _server| {
                c.push(format!(
                    "portal:{}:{}:{:?}",
                    event.world,
                    event.blocks.len(),
                    event.reason
                ));
                maybe_cancel(event, &c, "portal");
            },
        );

        Ok(())
    }
}

fn record(game: &mut ServerGame<'_>) -> Arc<Control> {
    let control = Arc::new(Control::default());
    game.plugin_host_mut()
        .plugins_mut()
        .register(Box::new(Recorder {
            meta: PluginMeta::new("lot3a-recorder", "1.0.0")
                .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
            control: Arc::clone(&control),
        }))
        .unwrap();
    game.plugin_boot().unwrap();
    control
}

fn cancel(control: &Control, prefix: &str) {
    control.cancel(prefix);
}

fn some_line<'a>(lines: &'a [String], prefix: &str) -> &'a str {
    lines
        .iter()
        .find(|line| line.starts_with(prefix))
        .map(String::as_str)
        .unwrap_or_else(|| panic!("no {prefix} line in {lines:?}"))
}

fn placing_guest(game: &mut ServerGame<'_>, guest: u128, slot: usize, stack: Option<&str>) {
    game.server
        .lan
        .as_mut()
        .unwrap()
        .hub
        .guests
        .update_connection(12, |g| {
            g.uuid = guest;
            g.selected = slot;
            g.inventory[slot] = stack.map(|name| sunrise_items::items::ItemStack::new(name, 1));
        })
        .unwrap();
}

/// `HostEvent::Left` announces the quit for a fake player before its cleanup.
#[test]
fn engine_player_quit_reaches_the_listener_for_a_guest() {
    use sunrise_sim::lan::hub::HostEvent;
    with_guests(|game| {
        let control = record(game);
        let guest = game.server.lan.as_mut().unwrap().hub.guests.remove(0);
        let event = HostEvent::Left(Box::new(guest));
        let host = game.server.lan.take().unwrap();
        game.server.lan = game.lan_process_events(host, [event], &[], [3.0, 64.0, 5.0]);
        assert_eq!(some_line(&control.lines(), "quit:"), "quit:12");
    });
}

/// `guest_interact` is announced with the clicked entity and hand; a veto refuses the use
/// before the target is touched.
#[test]
fn engine_interact_entity_cancellation_refuses_the_use() {
    use sunrise_core::geometry::Vec3;
    use sunrise_sim::first_person_sim::Hand;
    use sunrise_sim::mobs::Mob;
    with_guests(|game| {
        let control = record(game);
        cancel(&control, "interact_entity");
        let kind = game.res.mob_types().get("minecraft:pig").unwrap().clone();
        let id = game.server.next_entity.max(80) + 1;
        game.server.next_entity = id;
        let pig = Mob::new(id, kind, Vec3::new(3.0, 64.0, 5.0), 0.0);
        game.common.entities.mobs.push(pig);
        let gi = game.guest_index(12).unwrap();
        let used = game
            .guest_interact(12, gi, id as i32, Hand::Main, [3.0, 64.0, 5.0])
            .unwrap();
        assert!(!used, "the cancelled interaction reports no use");
        assert_eq!(
            some_line(&control.lines(), "interact_entity:"),
            format!("interact_entity:12:{id}:Hand")
        );
    });
}

/// Taking the book out of a lectern's menu is announced before the block entity changes, and a
/// veto leaves the book in place.
#[test]
fn engine_take_lectern_book_cancellation_keeps_the_book() {
    use sunrise_level::containers::{BlockEntity, Lectern};
    with_guests(|game| {
        let control = record(game);
        cancel(&control, "lectern");
        game.server.lan_acting_uuid = Some(12);
        let key = (8, 64, 8);
        game.common.world.block_entities.insert(
            key,
            BlockEntity::Lectern(Lectern {
                book: Some(sunrise_items::items::ItemStack::new(
                    "minecraft:written_book",
                    1,
                )),
                page: 3,
            }),
        );
        let mut menu = game.lectern_menu(key).unwrap();
        menu.set_slot(&game.menu_env(), 0, None);
        game.lectern_menu_done(key, &menu);
        assert_eq!(
            some_line(&control.lines(), "lectern:"),
            "lectern:12:8:64:8:minecraft:written_book:1"
        );
        let Some(BlockEntity::Lectern(l)) = game.world.block_entities.get(&key) else {
            panic!("the lectern is still there")
        };
        assert_eq!(l.book.as_ref().map(|b| b.count), Some(1));
        assert_eq!(l.page, 3, "the page is untouched too");
    });
}

/// An unrecognised custom payload reaches the plugin message listener.
#[test]
fn engine_custom_payload_reaches_the_plugin_message_listener() {
    use sunrise_protocol::packets::custom_payload::CustomPayload;
    use sunrise_protocol::packets::play::Serverbound as S;
    with_guests(|game| {
        let control = record(game);
        game.lan_guest_packet(
            12,
            S::CustomPayload(CustomPayload {
                channel: "example:probe".to_owned(),
                data: vec![1, 2, 3],
            }),
        );
        assert_eq!(
            some_line(&control.lines(), "plugin_message:"),
            "plugin_message:12:example:probe:[1, 2, 3]"
        );
    });
}

/// A guest pickup is announced before the item is taken; a veto leaves it on the ground.
#[test]
fn engine_item_pickup_cancellation_leaves_the_item() {
    with_guests(|game| {
        let control = record(game);
        cancel(&control, "pickup");
        game.spawn_item(
            sunrise_items::items::ItemStack::new("minecraft:diamond", 3),
            [3.0, 64.0, 5.0],
            [0.0; 3],
            0,
        );
        let item_id = game.common.entities.dropped[0].core.id;
        let gi = game.guest_index(12).unwrap();
        game.guest_pickups(gi);
        assert_eq!(
            some_line(&control.lines(), "pickup:"),
            format!("pickup:12:{item_id}:minecraft:diamond:3")
        );
        assert_eq!(game.common.entities.dropped.len(), 1, "the item stays");
    });
}

/// Eating announces the new food level before it is written; a veto keeps the old level while
/// the item is still consumed.
#[test]
fn engine_food_level_change_cancellation_keeps_the_old_level() {
    with_guests(|game| {
        let control = record(game);
        cancel(&control, "food");
        placing_guest(game, 12, 0, Some("minecraft:apple"));
        let stack = sunrise_items::items::ItemStack::new("minecraft:apple", 1);
        let info = game.res.items().get("minecraft:apple").cloned().unwrap();
        game.as_guest(12, |g| {
            g.common.player.as_mut().unwrap().health.food.food = 10;
            let slot = g.common.held_slot();
            *g.common.held_mut() = Some(stack.clone());
            g.complete_using_item(slot, &stack, &info);
            assert_eq!(
                g.common.player.as_ref().unwrap().health.food.food,
                10,
                "the veto keeps the old level"
            );
        });
        assert_eq!(
            some_line(&control.lines(), "food:"),
            "food:12:14:Some((\"minecraft:apple\", 1))"
        );
    });
}

/// A spawned projectile is announced before it joins the level; a veto spawns nothing.
#[test]
fn engine_projectile_launch_cancellation_spawns_nothing() {
    use sunrise_core::geometry::Vec3;
    use sunrise_sim::projectiles::{Projectile, ProjectileKind};
    with_guests(|game| {
        let control = record(game);
        cancel(&control, "launch");
        let shot = Projectile::new(ProjectileKind::Snowball, Vec3::new(3.0, 64.0, 5.0), None);
        let stack = sunrise_items::items::ItemStack::new("minecraft:snowball", 1);
        assert!(game.spawn_projectile(shot, &stack).is_none());
        assert!(game.common.entities.projectiles.is_empty());
        assert!(some_line(&control.lines(), "launch:").starts_with("launch:"));
    });
}

fn piston_run(cancel: bool) -> (bool, Vec<String>) {
    use sunrise_world::level::flags;
    let mut outcome = (false, Vec::new());
    with_resident_guests(|game| {
        let control = record(game);
        if cancel {
            control.cancel("piston");
        }
        game.set_test_block_state((6, 100, 6), "minecraft:piston", flags::UPDATE_ALL);
        game.set_test_block_state((6, 100, 5), "minecraft:dirt", flags::UPDATE_ALL);
        game.set_test_block_state((6, 100, 7), "minecraft:redstone_block", flags::UPDATE_ALL);
        for _ in 0..4 {
            game.tick_world(true).unwrap();
        }
        let dirt = game
            .common
            .pack
            .assets
            .registry
            .default_state("minecraft:dirt")
            .unwrap();
        let moved = game.common.world.block(6, 100, 4) == dirt;
        outcome = (moved, control.lines());
    });
    outcome
}

/// A piston extend is announced with the resolved push list; cancelling it leaves the block in
/// place, while an uncancelled run moves it.
#[test]
fn engine_piston_extend_cancellation_keeps_the_pushed_block() {
    let (moved, lines) = piston_run(true);
    assert!(!moved, "the vetoed push leaves the block where it was");
    let line = some_line(&lines, "piston:");
    assert!(line.contains("North"), "{line}");
    assert!(
        line.contains("(6, 100, 5)"),
        "the push list is resolved: {line}"
    );
    assert_eq!(
        some_line(&lines, "piston_world:"),
        "piston_world:minecraft:overworld:minecraft:overworld"
    );

    let (moved, lines) = piston_run(false);
    assert!(moved, "the allowed push moves the block one step");
    assert!(some_line(&lines, "piston:").contains("(6, 100, 5)"));
}

fn piston_state(
    game: &ServerGame<'_>,
    name: &str,
    properties: &[(&str, &str)],
) -> sunrise_world::registry::BlockStateId {
    game.common
        .pack
        .assets
        .registry
        .resolve(&sunrise_world::chunk::BlockState {
            name: name.to_owned(),
            properties: properties
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        })
        .unwrap()
}

/// Extend a piston, then remove its power, ticking each move through to its end.
fn piston_cycle(game: &mut ServerGame<'_>, sticky: bool, cancel_retract: bool, control: &Control) {
    use sunrise_world::level::flags;
    if cancel_retract {
        control.cancel("piston_retract");
    }
    let piston = if sticky {
        "minecraft:sticky_piston"
    } else {
        "minecraft:piston"
    };
    game.set_test_block_state((6, 100, 6), piston, flags::UPDATE_ALL);
    game.set_test_block_state((6, 100, 5), "minecraft:dirt", flags::UPDATE_ALL);
    game.set_test_block_state((6, 100, 7), "minecraft:redstone_block", flags::UPDATE_ALL);
    for _ in 0..4 {
        game.tick_world(true).unwrap();
    }
    game.set_test_block_state((6, 100, 7), "minecraft:air", flags::UPDATE_ALL);
    for _ in 0..4 {
        game.tick_world(true).unwrap();
    }
}

fn piston_lines(sticky: bool, cancel_retract: bool) -> Vec<String> {
    let mut lines = Vec::new();
    with_resident_guests(|game| {
        let control = record(game);
        piston_cycle(game, sticky, cancel_retract, &control);
        lines = control.lines();
    });
    lines
}

/// Each move is announced exactly once: the retract reports the piston's facing, the pulled block
/// for a sticky piston and an empty list for an ordinary one.
#[test]
fn engine_piston_events_fire_once_per_move() {
    for sticky in [false, true] {
        let lines = piston_lines(sticky, false);
        let extends = lines
            .iter()
            .filter(|line| line.starts_with("piston:"))
            .count();
        let retracts = lines
            .iter()
            .filter(|line| line.starts_with("piston_retract:"))
            .count();
        assert_eq!(extends, 1, "one extend event: {lines:?}");
        assert_eq!(retracts, 1, "one retract event: {lines:?}");
        assert_eq!(
            some_line(&lines, "piston:"),
            format!("piston:6:100:6:North:{sticky}:[(6, 100, 5)]")
        );
        let pulled = if sticky {
            "true:[(6, 100, 4)]"
        } else {
            "false:[]"
        };
        assert_eq!(
            some_line(&lines, "piston_retract:"),
            format!("piston_retract:6:100:6:North:{pulled}")
        );
        assert_eq!(
            some_line(&lines, "piston_retract_world:"),
            "piston_retract_world:minecraft:overworld:minecraft:overworld"
        );
    }
}

/// A retract is vetoed before any write, so the piston stays extended with its head in place.
#[test]
fn engine_piston_retract_cancellation_keeps_the_piston_extended() {
    for sticky in [false, true] {
        with_resident_guests(|game| {
            let control = record(game);
            piston_cycle(game, sticky, true, &control);
            let lines = control.lines();
            let pulled = if sticky {
                "true:[(6, 100, 4)]"
            } else {
                "false:[]"
            };
            assert_eq!(
                some_line(&lines, "piston_retract:"),
                format!("piston_retract:6:100:6:North:{pulled}")
            );
            let piston = if sticky {
                "minecraft:sticky_piston"
            } else {
                "minecraft:piston"
            };
            assert_eq!(
                game.common.world.block(6, 100, 6),
                piston_state(game, piston, &[("facing", "north"), ("extended", "true")]),
                "the vetoed retract keeps the piston extended"
            );
            let head = if sticky { "sticky" } else { "normal" };
            assert_eq!(
                game.common.world.block(6, 100, 5),
                piston_state(
                    game,
                    "minecraft:piston_head",
                    &[("facing", "north"), ("type", head)]
                ),
                "the vetoed retract leaves the head"
            );
            assert_eq!(
                game.common.world.block(6, 100, 4),
                game.common
                    .pack
                    .assets
                    .registry
                    .default_state("minecraft:dirt")
                    .unwrap(),
                "the pushed block stays where the extend left it"
            );
        });
    }
}

/// An entity blast is announced with its block list; a veto keeps every block, while the
/// blast still hurts entities (the engine keeps the damage walk).
#[test]
fn engine_entity_explode_cancellation_keeps_the_blocks() {
    use sunrise_sim::health::DirectEntity;
    with_resident_guests(|game| {
        let control = record(game);
        cancel(&control, "explode");
        let stone = game
            .common
            .pack
            .assets
            .registry
            .resolve(&sunrise_world::chunk::BlockState {
                name: "minecraft:stone".into(),
                properties: Default::default(),
            })
            .unwrap();
        game.common.world.set(3, 64, 5, stone).unwrap();
        game.server_explode_from(
            [3.5, 64.5, 5.5],
            2.0,
            crate::game::explosion::BlockInteraction::Destroy,
            false,
            crate::game::explosion::ExplosionSource::default().with_entity(
                71,
                "minecraft:tnt",
                DirectEntity::Other,
            ),
        )
        .unwrap();
        assert!(
            some_line(&control.lines(), "explode:71:").starts_with("explode:71:"),
            "{:?}",
            control.lines()
        );
        assert_eq!(
            game.world.block(3, 64, 5),
            stone,
            "a cancelled explosion keeps the block"
        );
    });
}

/// A guest death is announced before the inventory drops; a veto keeps the items, while the
/// experience still drops (the engine has no keep-experience path).
#[test]
fn engine_player_death_cancellation_keeps_the_inventory() {
    with_resident_guests(|game| {
        let control = record(game);
        cancel(&control, "death");
        game.server
            .lan
            .as_mut()
            .unwrap()
            .hub
            .guests
            .update_connection(12, |g| {
                g.health = 0.0;
                g.inventory[0] = Some(sunrise_items::items::ItemStack::new("minecraft:diamond", 3));
            })
            .unwrap();
        let gi = game.guest_index(12).unwrap();
        game.guest_die(gi, 12);
        assert!(some_line(&control.lines(), "death:12:").starts_with("death:12:1:false:"));
        let guest = game.server.lan.as_ref().unwrap().hub.guest(12).unwrap();
        assert_eq!(
            guest.inventory[0].as_ref().map(|s| s.count),
            Some(3),
            "the veto keeps the inventory"
        );
    });
}

/// The general hurt path announces a hit by another entity; a veto refuses the damage.
#[test]
fn engine_damage_by_entity_cancellation_refuses_the_hit() {
    use crate::game::server_side::general_server::hurt_tests::with_general_fixture;
    use sunrise_core::geometry::Vec3;
    use sunrise_sim::mobs::Mob;
    with_general_fixture(|game, target| {
        let control = record(game);
        cancel(&control, "damage_entity");
        let pig_kind = game.res.mob_types().get("minecraft:pig").unwrap().clone();
        let pig = game.server.next_entity.max(80) + 1;
        game.server.next_entity = pig;
        game.common
            .entities
            .mobs
            .push(Mob::new(pig, pig_kind, Vec3::new(2.0, 64.0, 2.0), 0.0));
        assert!(!game.hurt_target(
            crate::game::commands::Target::General(target),
            4.0,
            "minecraft:mob_attack",
            Some(crate::game::commands::Target::Mob(pig)),
            Some(crate::game::commands::Target::Mob(pig)),
            None,
        ));
        assert!(some_line(&control.lines(), "damage_entity:").contains(":4:"));
    });
}

/// The general hurt path announces a block hit (no causing entity) with the block position; a
/// veto refuses the damage.
#[test]
fn engine_damage_by_block_cancellation_refuses_the_hit() {
    use crate::game::server_side::general_server::hurt_tests::with_general_fixture;
    with_general_fixture(|game, target| {
        let control = record(game);
        cancel(&control, "damage_block");
        assert!(!game.hurt_target(
            crate::game::commands::Target::General(target),
            2.0,
            "minecraft:cactus",
            None,
            None,
            Some([1.5, 64.0, 1.5]),
        ));
        assert!(some_line(&control.lines(), "damage_block:").contains(":2"));
    });
}

/// An enderman's carried block is announced before it is placed; a veto keeps the block.
#[test]
fn engine_entity_change_block_cancellation_keeps_the_block() {
    use sunrise_core::geometry::Vec3;
    use sunrise_sim::mobs::Mob;
    with_resident_guests(|game| {
        let control = record(game);
        cancel(&control, "change_block");
        let kind = game
            .res
            .mob_types()
            .get("minecraft:enderman")
            .unwrap()
            .clone();
        let id = game.server.next_entity.max(90) + 1;
        game.server.next_entity = id;
        let mut mob = Mob::new(id, kind, Vec3::new(3.0, 64.0, 5.0), 0.0);
        let carried = game
            .common
            .pack
            .assets
            .registry
            .resolve(&sunrise_world::chunk::BlockState {
                name: "minecraft:stone".into(),
                properties: Default::default(),
            })
            .unwrap();
        mob.extra.carried = Some(carried);
        game.common.entities.mobs.push(mob.clone());
        // A floor to place the block on.
        game.common.world.set(3, 63, 5, carried).unwrap();
        game.enderman_place_block(id, [3, 64, 5], carried, &[])
            .unwrap();
        assert!(some_line(&control.lines(), "change_block:").contains(":minecraft:stone"));
        assert_ne!(game.world.block(3, 64, 5), carried, "nothing was placed");
    });
}

/// A mob spawn is announced before it joins the level; a veto never adds it.
#[test]
fn engine_creature_spawn_cancellation_adds_no_mob() {
    use sunrise_gameplay_common::game::creatures::SpawnSite;
    with_guests(|game| {
        let control = record(game);
        cancel(&control, "spawn");
        let before = game.common.entities.mobs.len();
        assert!(
            game.spawn_mob("minecraft:pig", [3.0, 64.0, 5.0], false, SpawnSite::Raw)
                .is_none()
        );
        assert_eq!(game.common.entities.mobs.len(), before);
        assert!(some_line(&control.lines(), "spawn:").contains("minecraft:pig"));
    });
}

/// A hanging place is announced with the new entity before it is added; a veto stops it.
#[test]
fn engine_hanging_place_cancellation_keeps_the_world() {
    with_guests(|game| {
        let control = record(game);
        cancel(&control, "hang_place");
        game.server.lan_acting_uuid = Some(12);
        assert!(game.hanging_place_cancelled(77, "minecraft:painting", [8, 64, 8]));
        assert_eq!(
            some_line(&control.lines(), "hang_place:"),
            "hang_place:77:Some(12):8:64:8"
        );
    });
}

/// A hanging break is announced before it is removed; a veto keeps the frame.
#[test]
fn engine_hanging_break_cancellation_keeps_the_frame() {
    use sunrise_sim::entities::ItemFrame;
    with_guests(|game| {
        let control = record(game);
        cancel(&control, "hang_break");
        game.server.lan_acting_uuid = Some(12);
        game.server.lan_acting = Some(12);
        let frame = ItemFrame {
            attachment_lifetime: Default::default(),
            join: Default::default(),
            id: 88,
            pos: [8, 64, 8],
            facing: 2,
            glow: false,
            item: None,
            rotation: 0,
            drop_chance: 1.0,
            fixed: false,
            invisible: false,
            check_interval: 0,
            ticks: 0,
            custom_name: None,
            random: sunrise_level::random_source::entity(),
        };
        game.common.entities.item_frames.push(frame);
        game.hit_frame_by(0, true, false, None, false);
        assert_eq!(
            some_line(&control.lines(), "hang_break:"),
            "hang_break:88:Entity:Some(12)"
        );
        assert_eq!(
            game.common.entities.item_frames.len(),
            1,
            "the veto keeps the frame"
        );
    });
}

/// A dispenser's item is announced before its behaviour runs; a veto leaves it in the slot.
#[test]
fn engine_dispense_cancellation_keeps_the_item() {
    use std::ops::ControlFlow;
    use sunrise_core::geometry::Direction;
    with_guests(|game| {
        let control = record(game);
        cancel(&control, "dispense");
        let stack = sunrise_items::items::ItemStack::new("minecraft:arrow", 1);
        let result = game
            .dispense_item((3, 64, 5), Direction::Down, stack.clone())
            .unwrap();
        let ControlFlow::Continue(Some(left)) = result else {
            panic!("a cancelled dispense returns the slot's stack")
        };
        assert_eq!(left.count, 1);
        assert!(game.common.entities.projectiles.is_empty());
        assert_eq!(
            some_line(&control.lines(), "dispense:"),
            "dispense:3:64:5:minecraft:arrow"
        );
    });
}

/// A full bucket's pour is announced before the fluid is written; a veto keeps both the
/// water source out of the world and the full bucket in the hand.
#[test]
fn engine_bucket_empty_cancellation_keeps_the_bucket() {
    use sunrise_gameplay_common::hit::Hit;
    with_resident_guests(|game| {
        let control = record(game);
        cancel(&control, "bucket_empty");
        let stone = game
            .common
            .pack
            .assets
            .registry
            .default_state("minecraft:stone")
            .unwrap();
        game.common.world.set(3, 63, 5, stone).unwrap();
        let air = game
            .common
            .pack
            .assets
            .registry
            .default_state("minecraft:air")
            .unwrap();
        let stack = sunrise_items::items::ItemStack::new("minecraft:water_bucket", 1);
        game.as_guest(12, |g| {
            g.common.creative = false;
            *g.common.held_mut() = Some(stack.clone());
            g.server.forced_hit = Some(Hit {
                pos: [3, 63, 5],
                face: [0, 1, 0],
                point: [3.5, 64.0, 5.5],
                inside: false,
            });
            g.use_tool(&stack, true).unwrap();
            g.server.forced_hit = None;
            assert_eq!(g.world.block(3, 64, 5), air, "nothing was poured");
            assert_eq!(
                g.common.held().map(|s| &*s.item),
                Some("minecraft:water_bucket"),
                "the veto keeps the full bucket"
            );
        });
        assert_eq!(
            some_line(&control.lines(), "bucket_empty:"),
            "bucket_empty:12:3:64:5:minecraft:water_bucket"
        );
    });
}

/// An empty bucket's fill is announced before the fluid is taken; a veto keeps the source
/// and the empty bucket.
#[test]
fn engine_bucket_fill_cancellation_keeps_the_source() {
    use sunrise_gameplay_common::hit::Hit;
    with_resident_guests(|game| {
        let control = record(game);
        cancel(&control, "bucket_fill");
        let water = game
            .common
            .pack
            .assets
            .registry
            .default_state("minecraft:water")
            .unwrap();
        game.common.world.set(3, 64, 5, water).unwrap();
        let stack = sunrise_items::items::ItemStack::new("minecraft:bucket", 1);
        game.as_guest(12, |g| {
            g.common.creative = false;
            *g.common.held_mut() = Some(stack.clone());
            g.server.forced_hit = Some(Hit {
                pos: [3, 64, 5],
                face: [0, 1, 0],
                point: [3.5, 65.0, 5.5],
                inside: false,
            });
            g.use_tool(&stack, true).unwrap();
            g.server.forced_hit = None;
            assert_eq!(g.world.block(3, 64, 5), water, "the source stays");
            assert_eq!(
                g.common.held().map(|s| &*s.item),
                Some("minecraft:bucket"),
                "the veto keeps the empty bucket"
            );
        });
        assert_eq!(
            some_line(&control.lines(), "bucket_fill:"),
            "bucket_fill:12:3:64:5:minecraft:bucket"
        );
    });
}

/// Placing food on a campfire is announced before the slot fills; a veto keeps it empty.
#[test]
fn engine_campfire_start_cancellation_keeps_the_slot_empty() {
    use sunrise_level::containers::{BlockEntity, Campfire};
    with_resident_guests(|game| {
        let control = record(game);
        cancel(&control, "campfire");
        let state = game
            .common
            .pack
            .assets
            .registry
            .default_state("minecraft:campfire")
            .unwrap();
        game.common.world.set(3, 64, 5, state).unwrap();
        game.common.world.block_entities.insert(
            (3, 64, 5),
            BlockEntity::Campfire(Box::new(Campfire {
                items: std::array::from_fn(|_| None),
                progress: [0; 4],
                total: [0; 4],
            })),
        );
        let stack = sunrise_items::items::ItemStack::new("minecraft:beef", 1);
        game.as_guest(12, |g| {
            *g.common.held_mut() = Some(stack.clone());
            assert_eq!(g.use_on_campfire([3, 64, 5]).unwrap(), Some(false));
        });
        let Some(BlockEntity::Campfire(c)) = game.world.block_entities.get(&(3, 64, 5)) else {
            panic!("the campfire is still there")
        };
        assert!(
            c.items.iter().all(Option::is_none),
            "the veto leaves every slot empty"
        );
        assert_eq!(
            some_line(&control.lines(), "campfire:"),
            "campfire:3:64:5:minecraft:beef:Some(12)"
        );
    });
}

/// A fertilize is announced with the blocks it wrote; a veto restores them, so the crop
/// keeps its age and the meal stays in the hand.
#[test]
fn engine_fertilize_cancellation_keeps_the_crop() {
    use sunrise_gameplay_common::hit::Hit;
    with_resident_guests(|game| {
        let control = record(game);
        cancel(&control, "fertilize");
        let crop = game
            .common
            .pack
            .assets
            .registry
            .default_state("minecraft:wheat")
            .unwrap();
        let farmland = game
            .common
            .pack
            .assets
            .registry
            .default_state("minecraft:farmland")
            .unwrap();
        game.common.world.set(3, 63, 5, farmland).unwrap();
        game.common.world.set(3, 64, 5, crop).unwrap();
        let stack = sunrise_items::items::ItemStack::new("minecraft:bone_meal", 1);
        game.with_player_actor(|g| {
            g.common.creative = false;
            *g.common.held_mut() = Some(stack.clone());
            let hit = Hit {
                pos: [3, 64, 5],
                face: [0, 1, 0],
                point: [3.5, 65.0, 5.5],
                inside: false,
            };
            g.server.forced_hit = Some(hit);
            g.use_hand(Some(&hit)).unwrap();
            g.server.forced_hit = None;
            assert_eq!(g.world.block(3, 64, 5), crop, "the veto restores the crop");
            assert_eq!(
                g.common.held().map(|s| &*s.item),
                Some("minecraft:bone_meal"),
                "the veto keeps the meal"
            );
        });
        let lines = control.lines();
        let line = some_line(&lines, "fertilize:");
        assert!(line.contains("minecraft:wheat"), "{line}");
        assert!(!line.ends_with(":0"), "the growth wrote blocks: {line}");
    });
}

/// A portal creation is announced before the frame is written; a veto builds nothing. The
/// engine finds the target column inside the world's placement search, so the pre-event has no
/// block list yet.
#[test]
fn engine_portal_create_cancellation_builds_nothing() {
    use crate::game::nether_portal::Plan;
    use sunrise_core::{geometry::Vec3, position::BlockPos};
    with_resident_guests(|game| {
        let control = record(game);
        cancel(&control, "portal");
        let plan = Plan {
            dim: sunrise_gameplay_common::game::Dim::Nether,
            approximate: BlockPos::new(3, 64, 5),
            entry_x_axis: true,
            offset: Vec3::ZERO,
            width: 0.6,
            height: 1.8,
            end: false,
            from_end: false,
        };
        assert!(game.create_exit_portal(&plan).is_none());
        assert!(
            some_line(&control.lines(), "portal:").contains("NetherPair"),
            "{:?}",
            control.lines()
        );
    });
}
