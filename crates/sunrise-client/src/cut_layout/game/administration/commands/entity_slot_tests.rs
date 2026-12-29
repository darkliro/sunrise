//! The slots of `SlotRanges` an entity keeps outside its equipment, through `/item`,
//! `/loot replace` and `execute if items`: a carrier's `mob.inventory`, a chested mount's
//! `horse.chest` and `horse`, and a player's `player.cursor` and `player.crafting`.
use super::loot_slot_tests::{loot_replace, with_loot_game};
use std::sync::{Arc, atomic::AtomicI32, mpsc};
use sunrise_gameplay::game::ServerGame;
use sunrise_gameplay::game::server_side::ServerTurn;
use sunrise_items::items::ItemStack;
use sunrise_protocol::{
    buf::Reader,
    packets::{configuration::ClientInformation, play::Clientbound},
};
use sunrise_sim::lan::{
    ActorIdentity, Joined, NetConfig, Out, PlayerSender, PlayerSlab, guest::Guest, hub::HubConfig,
};

const CONN: u32 = 2;
const PLAYER: &str = "@a[name=Slots,limit=1]";

/// Runs `command` and returns the result `execute store` keeps: 0 for a command that failed.
fn result(game: &mut ServerGame<'_>, lp: &mut ServerTurn, command: &str) -> i32 {
    game.run_command(lp, "scoreboard objectives add slots dummy");
    assert!(game.run_command(lp, "scoreboard players set r slots -7"));
    game.run_command(
        lp,
        &format!("execute store result score r slots run {command}"),
    );
    game.score.board.score("r", "slots").unwrap().value
}

/// How many `item` the slots of `slots` hold together.
fn count(
    game: &mut ServerGame<'_>,
    lp: &mut ServerTurn,
    who: &str,
    slots: &str,
    item: &str,
) -> i32 {
    result(
        game,
        lp,
        &format!("execute if items entity {who} {slots} {item}"),
    )
}

fn replace(
    game: &mut ServerGame<'_>,
    lp: &mut ServerTurn,
    who: &str,
    slot: &str,
    with: &str,
) -> i32 {
    result(
        game,
        lp,
        &format!("item replace entity {who} {slot} with {with}"),
    )
}

/// Summons `entity` (an id and its NBT) and returns a selector of it alone.
fn summon(game: &mut ServerGame<'_>, lp: &mut ServerTurn, entity: &str) -> String {
    let (id, nbt) = entity.split_once(' ').unwrap_or((entity, ""));
    game.run_command(lp, "tag @e remove target");
    let nbt = [nbt, "NoAI:1b", r#"Tags:["target"]"#]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(",");
    assert!(
        game.run_command(lp, &format!("summon {id} 8 200 8 {{{nbt}}}")),
        "{entity}"
    );
    "@e[tag=target,limit=1]".into()
}

/// A player named `Slots` and what their connection is sent.
fn join(game: &mut ServerGame<'_>, lp: &mut ServerTurn) -> mpsc::Receiver<Out> {
    game.lan_host(
        lp,
        sunrise_gameplay::game::lan::LanSettings {
            port: 0,
            guest_commands: true,
            force_game_mode: false,
        },
        NetConfig {
            announce: false,
            ..NetConfig::loopback(0, "entity-slots".into(), 2)
        },
        HubConfig {
            default_game_mode: 0,
            guest_commands: true,
            force_game_mode: false,
            hardcore: false,
            view_distance: 2,
            simulation_distance: 2,
            allow_flight: false,
            seed: 0,
            max_players: 2,
            integrated: false,
            levels: Default::default(),
            level_seeds: Default::default(),
        },
    )
    .unwrap();
    let (tx, rx) = mpsc::channel();
    let (uuid, entity_id, at) = (u128::from(CONN), 1_000, [8.5, 200.0, 8.5]);
    let key = PlayerSlab::allocate(
        &mut game.server.players,
        ActorIdentity {
            conn: CONN,
            uuid,
            entity_id,
            fake: false,
            name: "Slots".into(),
        },
    )
    .unwrap();
    let mut guest = Guest::new(
        key,
        Joined {
            conn: CONN,
            uuid,
            name: "Slots".into(),
            properties: Vec::new(),
            info: ClientInformation::new(2),
            brand: "test".into(),
            sender: PlayerSender::new(tx, Arc::default()),
            latency: Arc::new(AtomicI32::new(0)),
            peer: sunrise_sim::lan::EffectivePeer::direct("127.0.0.1:25565".parse().unwrap()),
            expected: false,
        },
        entity_id,
        at,
        2,
    );
    guest.dimension = "minecraft:overworld".into();
    guest.placed = true;
    guest.loaded = true;
    let server = &mut game.server;
    server.players.get_mut(key).unwrap().body_parts().seed(at);
    let hub = &mut server.lan.as_mut().unwrap().hub;
    hub.guests.push(guest, &mut server.players);
    rx
}

/// The cursor (as slot -1) and inventory menu slots the player's client is sent by the end of a
/// tick, with how many items each holds.
fn synced(game: &mut ServerGame<'_>, rx: &mpsc::Receiver<Out>) -> Vec<(i16, i32)> {
    let server = &mut game.server;
    let hub = &mut server.lan.as_mut().unwrap().hub;
    let level = hub.register_level(sunrise_core::level_key::LevelKey::OVERWORLD);
    hub.sync_guest_after_tick(level, CONN, &mut server.players);
    rx.try_iter()
        .flat_map(|out| match out {
            Out::Packet(body) => vec![body],
            Out::Packets(bodies) => bodies,
            Out::Disconnect(reason) => panic!("player disconnected: {reason:?}"),
        })
        .filter_map(|body| {
            let mut reader = Reader::new(&body);
            let id = reader.varint().unwrap();
            match Clientbound::decode(id, reader.rest()).unwrap() {
                Clientbound::SetCursorItem(cursor) => {
                    Some((-1, cursor.item.map_or(0, |s| s.count)))
                }
                Clientbound::ContainerSetSlot(set) if set.container == 0 => {
                    Some((set.slot, set.item.map_or(0, |s| s.count)))
                }
                _ => None,
            }
        })
        .collect()
}

/// `/item replace`, `/item modify`, `/loot replace` and `execute if items` on one slot that
/// takes anything.
fn takes_every_command(game: &mut ServerGame<'_>, lp: &mut ServerTurn, who: &str, slot: &str) {
    assert_eq!(count(game, lp, who, slot, "*"), 0, "{who} {slot} at first");
    assert_eq!(replace(game, lp, who, slot, "diamond 3"), 1, "{who} {slot}");
    assert_eq!(count(game, lp, who, slot, "diamond"), 3, "{who} {slot}");
    let modify =
        format!(r#"item modify entity {who} {slot} {{type:"minecraft:set_count",count:5}}"#);
    assert_eq!(result(game, lp, &modify), 1, "{who} {slot}");
    assert_eq!(count(game, lp, who, slot, "diamond"), 5, "{who} {slot}");
    let said = loot_replace(game, lp, &format!("entity {who} {slot} 1"), &["emerald"]);
    assert_eq!(said, ("Dropped 1 [Emerald]".into(), 1), "{who} {slot}");
    assert_eq!(count(game, lp, who, slot, "emerald"), 1, "{who} {slot}");
    assert_eq!(count(game, lp, who, slot, "diamond"), 0, "{who} {slot}");
    assert_eq!(replace(game, lp, who, slot, "air"), 1, "{who} {slot}");
    assert_eq!(count(game, lp, who, slot, "*"), 0, "{who} {slot} at last");
}

/// The same commands on a slot the entity does not have.
fn refuses_every_command(game: &mut ServerGame<'_>, lp: &mut ServerTurn, who: &str, slot: &str) {
    assert_eq!(replace(game, lp, who, slot, "chest"), 0, "{slot}");
    assert_eq!(count(game, lp, who, slot, "*"), 0, "{slot}");
    let modify =
        format!(r#"item modify entity {who} {slot} {{type:"minecraft:set_count",count:5}}"#);
    assert_eq!(result(game, lp, &modify), 0, "{slot}");
    let said = loot_replace(game, lp, &format!("entity {who} {slot} 1"), &["chest"]);
    assert_eq!(said, ("Dropped 0 items".into(), 0), "{slot}");
}

/// `AbstractVillager.getSlot`, `Piglin.getSlot`, `Pillager.getSlot`, `AbstractHorse.getSlot`: the
/// first and last slot of each inventory, whose size a llama's strength sets.
#[test]
#[ignore = "daily"]
fn commands_reach_a_mobs_inventory_slots() {
    with_loot_game(|game| {
        game.with_turn(|game, lp| {
            for (entity, slots) in [
                ("villager", ["mob.inventory.0", "mob.inventory.7"]),
                ("wandering_trader", ["mob.inventory.0", "mob.inventory.7"]),
                ("piglin", ["mob.inventory.0", "mob.inventory.7"]),
                ("pillager", ["mob.inventory.0", "mob.inventory.4"]),
                ("donkey ChestedHorse:1b", ["horse.0", "horse.14"]),
                ("mule ChestedHorse:1b", ["horse.0", "horse.14"]),
                ("llama ChestedHorse:1b,Strength:1", ["horse.0", "horse.2"]),
                ("llama ChestedHorse:1b,Strength:3", ["horse.0", "horse.8"]),
                (
                    "trader_llama ChestedHorse:1b,Strength:5",
                    ["horse.0", "horse.14"],
                ),
            ] {
                let who = summon(game, lp, entity);
                for slot in slots {
                    takes_every_command(game, lp, &who, slot);
                }
            }
        });
    });
}

/// `Entity.getSlot` is null past the inventory, and for every mob without one: an allay carries
/// an item no command addresses, and only a donkey, mule or llama has `horse.chest`.
#[test]
#[ignore = "daily"]
fn commands_pass_over_the_slots_a_mob_does_not_have() {
    with_loot_game(|game| {
        game.with_turn(|game, lp| {
            for (entity, slots) in [
                ("pillager", &["mob.inventory.5", "mob.inventory.7"][..]),
                ("piglin_brute", &["mob.inventory.0"]),
                ("allay", &["mob.inventory.0"]),
                (
                    "zombie",
                    &[
                        "mob.inventory.0",
                        "horse.0",
                        "horse.chest",
                        "player.cursor",
                        "player.crafting.0",
                    ],
                ),
                ("villager", &["horse.0", "horse.chest"]),
                ("donkey", &["horse.0", "horse.14", "mob.inventory.0"]),
                ("llama Strength:5", &["horse.0"]),
                ("llama ChestedHorse:1b,Strength:1", &["horse.3", "horse.14"]),
                ("llama ChestedHorse:1b,Strength:3", &["horse.9"]),
                ("horse", &["horse.0", "horse.chest"]),
                ("skeleton_horse", &["horse.0", "horse.chest"]),
                ("zombie_horse", &["horse.0", "horse.chest"]),
                ("camel", &["horse.0", "horse.chest"]),
            ] {
                let who = summon(game, lp, entity);
                for slot in slots {
                    refuses_every_command(game, lp, &who, slot);
                }
            }
        });
    });
}

/// A stack put past an empty slot stays in its own slot, and `mob.inventory.*` reads them all.
#[test]
#[ignore = "daily"]
fn a_carriers_stacks_stay_in_their_slots() {
    with_loot_game(|game| {
        game.with_turn(|game, lp| {
            let who = summon(game, lp, "villager");
            assert_eq!(replace(game, lp, &who, "mob.inventory.6", "bread 2"), 1);
            assert_eq!(replace(game, lp, &who, "mob.inventory.3", "carrot 4"), 1);
            for slot in 0..8 {
                let held = match slot {
                    3 => 4,
                    6 => 2,
                    _ => 0,
                };
                let name = format!("mob.inventory.{slot}");
                assert_eq!(count(game, lp, &who, &name, "*"), held, "{name}");
            }
            assert_eq!(count(game, lp, &who, "mob.inventory.*", "*"), 6);
            assert_eq!(
                loot_replace(
                    game,
                    lp,
                    &format!("entity {who} mob.inventory.6 9"),
                    &["stone"; 9]
                ),
                ("Dropped 2 items".into(), 2)
            );
            assert_eq!(count(game, lp, &who, "mob.inventory.*", "stone"), 2);
        });
    });
}

/// `AbstractChestedHorse.getSlot(499)`: the slot holds a chest or nothing, putting one on opens
/// the `horse` slots and taking it off empties them without a drop.
#[test]
#[ignore = "daily"]
fn the_horse_chest_slot_puts_a_chest_on_and_takes_it_off() {
    with_loot_game(|game| {
        game.with_turn(|game, lp| {
            for (entity, slots) in [
                ("donkey", 15),
                ("mule", 15),
                ("llama Strength:2", 6),
                ("trader_llama Strength:4", 12),
            ] {
                let who = summon(game, lp, entity);
                let who = who.as_str();
                let last = format!("horse.{}", slots - 1);
                assert_eq!(count(game, lp, who, "horse.chest", "*"), 0, "{entity}");
                assert_eq!(
                    replace(game, lp, who, "horse.chest", "diamond"),
                    0,
                    "{entity}"
                );
                assert_eq!(replace(game, lp, who, "horse.chest", "trapped_chest"), 0);
                assert_eq!(count(game, lp, who, "horse.chest", "*"), 0, "{entity}");

                assert_eq!(
                    replace(game, lp, who, "horse.chest", "chest 3"),
                    1,
                    "{entity}"
                );
                assert_eq!(count(game, lp, who, "horse.chest", "chest"), 1, "{entity}");
                assert_eq!(replace(game, lp, who, &last, "stone 7"), 1, "{entity}");
                // A second chest, or none of anything else, leaves the contents alone.
                assert_eq!(
                    replace(game, lp, who, "horse.chest", "chest"),
                    1,
                    "{entity}"
                );
                assert_eq!(
                    replace(game, lp, who, "horse.chest", "diamond"),
                    0,
                    "{entity}"
                );
                let modify = format!(
                    r#"item modify entity {who} horse.chest {{type:"minecraft:set_count",count:5}}"#
                );
                assert_eq!(result(game, lp, &modify), 1, "{entity}");
                assert_eq!(count(game, lp, who, "horse.chest", "chest"), 1, "{entity}");
                assert_eq!(count(game, lp, who, "horse.*", "stone"), 7, "{entity}");

                assert_eq!(replace(game, lp, who, "horse.chest", "air"), 1, "{entity}");
                assert_eq!(count(game, lp, who, "horse.chest", "*"), 0, "{entity}");
                assert_eq!(count(game, lp, who, "horse.*", "*"), 0, "{entity}");
                assert_eq!(result(game, lp, "execute if entity @e[type=item]"), 0);

                // The chest goes on first, so the range fills the slots it opened.
                let mut items = vec!["chest"];
                items.resize(20, "stone");
                assert_eq!(
                    loot_replace(game, lp, &format!("entity {who} horse.chest 20"), &items),
                    (format!("Dropped {} items", slots + 1), slots + 1),
                    "{entity}"
                );
                assert_eq!(count(game, lp, who, "horse.*", "stone"), slots, "{entity}");
            }
        });
    });
}

/// `Player.getSlot(499)` is the cursor of the player's menu, which their client is sent.
#[test]
#[ignore = "daily"]
fn commands_reach_a_players_cursor() {
    with_loot_game(|game| {
        game.with_turn(|game, lp| {
            let rx = join(game, lp);
            takes_every_command(game, lp, PLAYER, "player.cursor");
            assert_eq!(synced(game, &rx), []);

            assert_eq!(replace(game, lp, PLAYER, "player.cursor", "diamond 3"), 1);
            let carried = |game: &ServerGame<'_>| {
                let host = game.server.lan.as_ref().unwrap();
                let record = game.server.players.by_conn(host, CONN).unwrap();
                record.common.carried.clone()
            };
            assert_eq!(carried(game), Some(ItemStack::new("minecraft:diamond", 3)));
            assert_eq!(synced(game, &rx), [(-1, 3)]);
            assert_eq!(replace(game, lp, PLAYER, "player.cursor", "air"), 1);
            assert_eq!(carried(game), None);
            assert_eq!(synced(game, &rx), [(-1, 0)]);

            // 499 is the number of `horse.chest` too, and a player has no `mob.inventory`.
            assert_eq!(replace(game, lp, PLAYER, "horse.chest", "stone 2"), 1);
            assert_eq!(count(game, lp, PLAYER, "player.cursor", "stone"), 2);
            refuses_every_command(game, lp, PLAYER, "mob.inventory.0");
        });
    });
}

/// `Player.getSlot(500..503)` is the player's own crafting grid, and a write makes its result
/// again (`InventoryMenu.slotsChanged`).
#[test]
#[ignore = "daily"]
fn commands_reach_a_players_crafting_grid() {
    with_loot_game(|game| {
        game.with_turn(|game, lp| {
            let rx = join(game, lp);
            for slot in 0..4 {
                takes_every_command(game, lp, PLAYER, &format!("player.crafting.{slot}"));
            }
            assert_eq!(synced(game, &rx), []);
            let grid = |game: &ServerGame<'_>| {
                let host = game.server.lan.as_ref().unwrap();
                let record = game.server.players.by_conn(host, CONN).unwrap();
                let shown = |stack: &Option<ItemStack>| {
                    stack
                        .as_ref()
                        .map(|s| (s.item.replace("minecraft:", ""), s.count))
                };
                (
                    record.server.craft2.each_ref().map(shown),
                    shown(&record.server.craft2_result),
                )
            };
            let holds = |item: &str, count| Some((item.to_owned(), count));

            // Menu slot 0 is the result, 1 to 4 the grid.
            let set = replace(game, lp, PLAYER, "player.crafting.2", "oak_log 3");
            assert_eq!(set, 1);
            assert_eq!(
                grid(game),
                (
                    [None, None, holds("oak_log", 3), None],
                    holds("oak_planks", 4)
                )
            );
            assert_eq!(synced(game, &rx), [(0, 4), (3, 3)]);

            // Two stacks make nothing.
            let said = loot_replace(
                game,
                lp,
                &format!("entity {PLAYER} player.crafting.3 5"),
                &["oak_log"; 5],
            );
            assert_eq!(said, ("Dropped 1 [Oak Log]".into(), 1));
            assert_eq!(
                grid(game),
                ([None, None, holds("oak_log", 3), holds("oak_log", 1)], None)
            );
            assert_eq!(synced(game, &rx), [(0, 0), (4, 1)]);
            assert_eq!(count(game, lp, PLAYER, "player.crafting.*", "oak_log"), 4);

            // 500 to 503 are `horse.0` to `horse.3` too; a player has none past them.
            assert_eq!(replace(game, lp, PLAYER, "horse.3", "air"), 1);
            assert_eq!(
                grid(game),
                (
                    [None, None, holds("oak_log", 3), None],
                    holds("oak_planks", 4)
                )
            );
            refuses_every_command(game, lp, PLAYER, "horse.4");
        });
    });
}
