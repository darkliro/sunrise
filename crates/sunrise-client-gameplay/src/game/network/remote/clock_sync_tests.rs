//! Vanilla 26.3 hands a client its world clocks at the boundary: `WORLD_CLOCK` syncs during
//! configuration, `PlayerList.sendLevelInfo` sends `ServerClockManager.createFullSyncPacket`
//! before the chunks, and `ClientboundSetTimePacket` updates `ClientClockManager`. A clock whose
//! holder exists but whose state never arrived reads 0, never the level's day time.
use crate::game::native_entity_refs::tests::with_client_game;
use std::sync::Arc;
use sunrise_gameplay_common::game::side_ops::world::WorldSideGameExt as _;
use sunrise_protocol::connection::Pipe;
use sunrise_protocol::packets::play::{self, Clientbound as C};

fn state(clock: i32, total_ticks: i64) -> play::ClockState {
    play::ClockState {
        clock,
        total_ticks,
        partial_tick: 0.0,
        rate: 1.0,
    }
}

/// A client joined to a server that syncs the Overworld's and the End's clocks, in the End.
fn joined_to_the_end(game: &mut crate::game::ClientGame<'_>) {
    let (client, _server) = Pipe::pair();
    game.connect_local(client, "ClockSyncTest").unwrap();
    let mut registries = (*game.client.remote.as_ref().unwrap().registries).clone();
    registries.registries.insert(
        "minecraft:world_clock".into(),
        vec![
            ("minecraft:overworld".into(), None),
            ("minecraft:the_end".into(), None),
            ("demo:moon".into(), None),
        ],
    );
    registries.registries.insert(
        "minecraft:dimension_type".into(),
        ["minecraft:overworld", "minecraft:the_end"]
            .into_iter()
            .map(|name| (name.to_owned(), None))
            .collect(),
    );
    game.set_registries(Arc::new(registries)).unwrap();
    let spawn = play::SpawnInfo {
        dimension_type: 1,
        dimension: "minecraft:the_end".into(),
        seed: 0,
        game_type: 1,
        previous_game_type: None,
        debug: false,
        flat: true,
        last_death: None,
        portal_cooldown: 0,
        sea_level: 63,
    };
    game.handle_packet(C::Login(play::Login {
        player_id: 7,
        hardcore: false,
        levels: vec!["minecraft:the_end".into()],
        max_players: 1,
        chunk_radius: 2,
        simulation_distance: 2,
        reduced_debug_info: false,
        show_death_screen: true,
        limited_crafting: false,
        spawn,
        online_mode: false,
        enforces_secure_chat: false,
    }))
    .unwrap();
}

/// A holder that has not been updated yet reads 0, not the level time another clock left, even
/// when it is the clock the level's own day time follows.
#[test]
fn an_unsynced_clock_reads_zero_not_the_levels_day_time() {
    with_client_game(|game| {
        joined_to_the_end(game);
        // The server's active clock is a pack's, whose state never reached this client, and the
        // day time another level left is 18 000.
        game.common.ui.active_clock = "demo:moon".into();
        game.common.world.day_time = 18_000;
        game.common.world.end_clock = 12_345;
        assert_eq!(game.side_remote_named_clock_time("demo:moon"), Some(0));
        assert_eq!(
            game.side_remote_named_clock_time("minecraft:the_end"),
            Some(0)
        );
        assert_eq!(
            game.side_remote_named_clock_time("minecraft:overworld"),
            Some(0)
        );
    });
}

/// The join's full sync gives every clock its own total, and a later `time set` on any one of
/// them moves only that clock.
#[test]
fn the_full_sync_delivers_each_clock_and_a_change_moves_only_it() {
    with_client_game(|game| {
        joined_to_the_end(game);
        game.handle_packet(C::SetTime(play::SetTime {
            game_time: 100,
            clocks: vec![state(0, 18_000), state(1, 6_000)],
        }))
        .unwrap();
        assert_eq!(
            game.side_remote_named_clock_time("minecraft:overworld"),
            Some(18_000)
        );
        assert_eq!(
            game.side_remote_named_clock_time("minecraft:the_end"),
            Some(6_000)
        );
        assert_eq!(game.common.world.day_time, 6_000, "the End's default clock");

        // `execute in minecraft:the_end run time set 6500` while the level follows the End.
        game.handle_packet(C::SetTime(play::SetTime {
            game_time: 100,
            clocks: vec![state(1, 6_500)],
        }))
        .unwrap();
        assert_eq!(
            game.side_remote_named_clock_time("minecraft:the_end"),
            Some(6_500)
        );
        assert_eq!(
            game.side_remote_named_clock_time("minecraft:overworld"),
            Some(18_000),
            "the Overworld's clock did not move"
        );
        assert_eq!(game.common.world.day_time, 6_500);

        // `time set` in the Overworld leaves the End's clock alone.
        game.handle_packet(C::SetTime(play::SetTime {
            game_time: 100,
            clocks: vec![state(0, 18_400)],
        }))
        .unwrap();
        assert_eq!(
            game.side_remote_named_clock_time("minecraft:overworld"),
            Some(18_400)
        );
        assert_eq!(
            game.side_remote_named_clock_time("minecraft:the_end"),
            Some(6_500)
        );
        assert_eq!(game.common.world.day_time, 6_500);
    });
}
