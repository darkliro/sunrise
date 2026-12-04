use crate::game::chat_common::end_clock_tests::game;
use sunrise_gameplay_common::game::Dim;
use sunrise_gameplay_common::game::GameGameExt1;
use sunrise_sim::save::Level;

/// `/time <line>`; the feedback it printed.
pub(crate) fn run(game: &mut sunrise_gameplay::game::ServerGame<'_>, line: &str) -> String {
    game.server.chat_capture = Some(Vec::new());
    assert!(game.run_command(&format!("time {line}")), "/time {line}");
    let lines = game.server.chat_capture.take().unwrap();
    lines.last().expect("feedback").plain()
}

#[test]
#[ignore = "daily"]
fn time_moves_the_clock_the_end_runs_on() {
    let mut resources = None;
    let mut game = game(&mut resources);
    let world = std::env::temp_dir().join(format!("sunrise-end-clock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&world);
    game.server.world_root = world.clone();
    // `DimensionTypes`: the End's dimension type's default clock.
    assert_eq!(
        game.dimension_type().default_clock.as_deref(),
        Some("minecraft:the_end")
    );
    assert_eq!(
        run(&mut game, "set 5000"),
        "Set minecraft:the_end to 5000 tick(s)"
    );
    // `/time` and the End's own clock are one instance, as in vanilla.
    assert_eq!(game.world.end_clock, 5_000);
    assert_eq!(
        run(&mut game, "query time"),
        "Clock minecraft:the_end is at 5000 tick(s)"
    );
    // It grows each tick the End's clock advances.
    game.advance_clock();
    game.advance_clock();
    assert_eq!(game.world.end_clock, 5_002);
    assert_eq!(
        run(&mut game, "query time"),
        "Clock minecraft:the_end is at 5002 tick(s)"
    );
    assert_eq!(
        run(&mut game, "add 1200"),
        "Set minecraft:the_end to 6202 tick(s)"
    );
    // `/time pause` stops that same clock, and `resume` starts it again.
    assert_eq!(run(&mut game, "pause"), "Paused clock minecraft:the_end");
    for _ in 0..5 {
        game.advance_clock();
    }
    assert_eq!(game.world.end_clock, 6_202);
    assert_eq!(run(&mut game, "resume"), "Resumed clock minecraft:the_end");
    game.advance_clock();
    assert_eq!(game.world.end_clock, 6_203);
    // The clock and its pause survive a save: vanilla packs every clock into
    // world_clocks.dat, and the world opens with them.
    assert_eq!(
        run(&mut game, "set 400"),
        "Set minecraft:the_end to 400 tick(s)"
    );
    assert_eq!(run(&mut game, "pause"), "Paused clock minecraft:the_end");
    game.sync_level();
    game.level.write(&world, &Default::default()).unwrap();
    game.save_world_state();
    let level = Level::read(&world).unwrap();
    assert_eq!(level.end_clock, Some(400));
    game.level = level;
    game.world.end_clock = game.level.end_clock.unwrap_or(game.level.time);
    game.load_world_state().unwrap();
    assert_eq!(
        run(&mut game, "query time"),
        "Clock minecraft:the_end is at 400 tick(s)"
    );
    game.advance_clock();
    assert_eq!(game.world.end_clock, 400, "the pause came back too");
    assert_eq!(run(&mut game, "resume"), "Resumed clock minecraft:the_end");
    game.advance_clock();
    assert_eq!(game.world.end_clock, 401);
    let _ = std::fs::remove_dir_all(&world);
}

/// The real command boundary -> hub -> guest packet path: paused +1, a set resets the fraction,
/// and ordinary ticks in two dimensions publish nothing.
#[test]
#[ignore = "daily"]
fn clock_commands_reach_guests_and_idle_ticks_send_no_clock() {
    use std::sync::{Arc, atomic::AtomicI32};
    use sunrise_gameplay::game::native_guest_turn_tests::with_guests_at;
    use sunrise_protocol::packets::configuration::ClientInformation;
    use sunrise_sim::lan::{Joined, PlayerSender, guest::Guest};

    fn guest_with_packets(
        server: &mut sunrise_gameplay::game::ServerGame<'_>,
        conn: u32,
        dimension: &str,
    ) -> std::sync::mpsc::Receiver<sunrise_sim::lan::Out> {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut guest = Guest::new(
            Joined {
                conn,
                uuid: u128::from(conn),
                name: format!("clock{conn}"),
                properties: Vec::new(),
                info: ClientInformation::new(8),
                brand: "vanilla".into(),
                sender: PlayerSender::new(tx, Arc::new(std::sync::atomic::AtomicUsize::new(0))),
                latency: Arc::new(AtomicI32::new(0)),
                address: "127.0.0.1:25565".parse().unwrap(),
                expected: false,
            },
            conn as i32,
            [3.0, 64.0, 5.0],
            8,
        );
        guest.placed = true;
        guest.loaded = true;
        guest.dimension = dimension.into();
        server.server.lan.as_mut().unwrap().hub.guests.push(guest);
        rx
    }

    fn clock_packets(
        rx: &std::sync::mpsc::Receiver<sunrise_sim::lan::Out>,
    ) -> Vec<Vec<(i32, i64, f32, f32)>> {
        use sunrise_protocol::packets::play::Clientbound as C;
        let mut packets = Vec::new();
        while let Ok(out) = rx.try_recv() {
            let sunrise_sim::lan::Out::Packet(body) = out else {
                continue;
            };
            let mut reader = sunrise_protocol::buf::Reader::new(&body);
            let id = reader.varint().unwrap();
            if let C::SetTime(packet) = C::decode(id, reader.rest()).unwrap()
                && !packet.clocks.is_empty()
            {
                packets.push(
                    packet
                        .clocks
                        .iter()
                        .map(|c| (c.clock, c.total_ticks, c.partial_tick, c.rate))
                        .collect(),
                );
            }
        }
        packets
    }

    with_guests_at(crate::prepared_test_root::prepared_root(&[]), |server| {
        let overworld = guest_with_packets(server, 20, "minecraft:overworld");
        let end = guest_with_packets(server, 21, "minecraft:the_end");
        server.dim = Dim::End;
        let end_id = server
            .server
            .lan
            .as_ref()
            .unwrap()
            .hub
            .sync
            .id("minecraft:world_clock", "minecraft:the_end")
            .expect("the End's clock");
        server.world.end_clock = 0;
        server.common.ui.end_clock = Default::default();
        assert!(server.as_console(|server| server.run_command("time pause")));
        let paused = vec![vec![(end_id, 0, 0.0, 0.0)]];
        assert_eq!(clock_packets(&overworld), paused, "a paused baseline");
        assert_eq!(clock_packets(&end), paused, "a guest in the End");
        assert!(server.as_console(|server| server.run_command("time add 1")));
        let stepped = vec![vec![(end_id, 1, 0.0, 0.0)]];
        assert_eq!(clock_packets(&overworld), stepped);
        assert_eq!(clock_packets(&end), stepped);
        assert!(server.as_console(|server| server.run_command("time resume")));
        assert_eq!(clock_packets(&overworld), vec![vec![(end_id, 1, 0.0, 1.0)]]);
        assert_eq!(clock_packets(&end), vec![vec![(end_id, 1, 0.0, 1.0)]]);
        // `setTotalTicks` restarts the fraction of a tick.
        server.common.ui.end_clock.partial = 0.5;
        assert!(server.as_console(|server| server.run_command("time set 6500")));
        let set = vec![vec![(end_id, 6_500, 0.0, 1.0)]];
        assert_eq!(clock_packets(&overworld), set);
        assert_eq!(clock_packets(&end), set);

        // Ordinary ticks with players in both dimensions send no clock at all.
        for _ in 0..5 {
            server.advance_clock();
        }
        assert!(clock_packets(&overworld).is_empty());
        assert!(clock_packets(&end).is_empty());
    });
}
