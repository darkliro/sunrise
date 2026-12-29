use sunrise_gameplay_common::game::remote::synced_local_use;

#[test]
fn the_server_stopping_the_use_lowers_the_shield() {
    // Player.disableShield's stopUsingItem: flags 0 or 2 while the
    // off-hand shield is raised (LocalPlayer.onSyncedDataUpdated →
    // stopUsingItem). stopUsingItem clears bit 0 and leaves bit 1, so a
    // main-hand stop is 0 and an off-hand stop is 2.
    let off = sunrise_gameplay::game::shield::OFFHAND_SLOT;
    assert_eq!(synced_local_use(Some((off, 12)), 0, 3, |_| true), None);
    assert_eq!(synced_local_use(Some((3, 5)), 0, 3, |_| true), None);
    assert_eq!(synced_local_use(Some((off, 12)), 2, 3, |_| true), None);
}

#[test]
fn the_server_starting_a_use_starts_it_in_that_hand() {
    let off = sunrise_gameplay::game::shield::OFFHAND_SLOT;
    assert_eq!(synced_local_use(None, 1, 4, |_| true), Some((4, 0)));
    assert_eq!(synced_local_use(None, 3, 4, |_| true), Some((off, 0)));
    // LivingEntity.startUsingItem needs an item in the hand.
    assert_eq!(synced_local_use(None, 1, 4, |_| false), None);
}

#[test]
fn matching_flags_leave_a_running_use_alone() {
    assert_eq!(synced_local_use(Some((2, 7)), 1, 2, |_| true), Some((2, 7)));
    assert_eq!(synced_local_use(None, 0, 2, |_| true), None);
}

#[test]
#[ignore = "daily"]
fn same_tick_use_stop_and_restart_still_sends_living_flags() {
    use crate::game::server_side::native_living_flags::tests::{guest_server, packets};
    use std::sync::{
        Arc,
        atomic::{AtomicI32, AtomicUsize},
    };
    use sunrise_gameplay_common::game::held_items::HeldItemsGameExt1 as _;
    use sunrise_gameplay_common::game::tables::GameItems as _;
    use sunrise_items::items::ItemStack;
    use sunrise_protocol::entity_data::Value;
    use sunrise_protocol::packets::configuration::ClientInformation;
    use sunrise_protocol::packets::play::Clientbound as C;
    use sunrise_sim::lan::{Joined, PlayerSender, guest::Guest};

    let add_guest = |srv: &mut sunrise_gameplay::game::ServerGame<'_>,
                     lp: &sunrise_gameplay::game::server_side::ServerTurn,
                     conn: u32| {
        let (tx, rx) = std::sync::mpsc::channel();
        let key = sunrise_sim::lan::PlayerSlab::allocate(
            &mut srv.server.players,
            sunrise_sim::lan::ActorIdentity {
                conn,
                uuid: u128::from(conn),
                entity_id: conn as i32,
                fake: false,
                name: format!("guest{conn}").into(),
            },
        )
        .unwrap();
        srv.server
            .players
            .get_mut(key)
            .unwrap()
            .body_parts()
            .seed([3.0, 64.0, 5.0]);
        let mut g = Guest::new(
            key,
            Joined {
                conn,
                uuid: u128::from(conn),
                name: format!("guest{conn}"),
                properties: Vec::new(),
                info: ClientInformation::new(8),
                brand: String::new(),
                sender: PlayerSender::new(tx, Arc::new(AtomicUsize::new(0))),
                latency: Arc::new(AtomicI32::new(0)),
                peer: sunrise_sim::lan::EffectivePeer::direct("127.0.0.1:1".parse().unwrap()),
                expected: false,
            },
            conn as i32,
            [3.0, 64.0, 5.0],
            10,
        );
        g.placed = true;
        g.loaded = true;
        g.loading = false;
        g.load_timeout = 0;
        g.dimension = lp.common.lv.dim().id().to_owned();
        g.sent_chunks.insert((0, 0));
        srv.server
            .lan
            .as_mut()
            .unwrap()
            .hub
            .guests
            .push(g, &mut srv.server.players);
        rx
    };

    let living_flags_for = |sent: &[C], id: i32| -> Vec<i8> {
        sent.iter()
            .filter_map(|packet| match packet {
                C::SetEntityData(data) if data.id == id => {
                    data.values.iter().find_map(|entry| match entry {
                        (8, _, Value::Byte(flags)) => Some(*flags),
                        _ => None,
                    })
                }
                _ => None,
            })
            .collect()
    };

    crate::game::server_side::native_entity_refs::tests::with_resident_game(|srv| {
        srv.with_turn(|srv, lp| {
            guest_server(srv, lp, false, false);
            let actor_rx = add_guest(srv, lp, 12);
            let observer_rx = add_guest(srv, lp, 13);
            srv.as_player(lp, 12, |_srv, lp| {
                lp.common.pl.selected = 0;
                lp.common.pl.inventory[0] = Some(ItemStack::new("minecraft:apple", 4));
                if let Some(player) = lp.common.pl.player.as_mut() {
                    player.health.food.food = 10;
                }
            })
            .unwrap();
            srv.tick_lan(lp, false);
            let _ = packets(&actor_rx);
            let _ = packets(&observer_rx);

            // Tick 1: start using an apple -> sends DATA_LIVING_ENTITY_FLAGS = 1.
            assert!(
                srv.as_player(lp, 12, |srv, lp| srv.start_using_item(lp))
                    .unwrap()
            );
            srv.tick_lan(lp, false);
            assert_eq!(living_flags_for(&packets(&actor_rx), 12), [1]);
            assert_eq!(living_flags_for(&packets(&observer_rx), 12), [1]);

            // Tick 2: complete the use and immediately start a second use in the
            // same tick -> final flag value is still 1, yet field 8 must be sent.
            let apple = ItemStack::new("minecraft:apple", 4);
            let info = srv.items().get("minecraft:apple").cloned().unwrap();
            assert!(
                srv.as_player(lp, 12, |srv, lp| {
                    srv.complete_using_item(lp, 0, &apple, &info);
                    srv.start_using_item(lp)
                })
                .unwrap()
            );
            srv.tick_lan(lp, false);
            let actor_pkts = packets(&actor_rx);
            assert!(actor_pkts.iter().any(|packet| matches!(
                packet,
                C::EntityEvent(event) if event.id == 12 && event.event == 9
            )));
            assert_eq!(living_flags_for(&actor_pkts, 12), [1]);
            assert_eq!(living_flags_for(&packets(&observer_rx), 12), [1]);

            // Tick 3: steady use without stop/start -> no redundant field 8 packet.
            srv.tick_lan(lp, false);
            assert!(living_flags_for(&packets(&actor_rx), 12).is_empty());
            assert!(living_flags_for(&packets(&observer_rx), 12).is_empty());

            // Tick 4: stop_using_item + start_using_item in the same tick -> sends field 8 = 1.
            assert!(
                srv.as_player(lp, 12, |srv, lp| {
                    srv.stop_using_item(lp, &apple);
                    srv.start_using_item(lp)
                })
                .unwrap()
            );
            srv.tick_lan(lp, false);
            assert_eq!(living_flags_for(&packets(&actor_rx), 12), [1]);
            assert_eq!(living_flags_for(&packets(&observer_rx), 12), [1]);
        });
    });
}

#[test]
#[ignore = "daily"]
fn client_restarts_use_when_same_living_flags_arrive_after_complete_event() {
    use sunrise_client_gameplay::game::client_side::native_client_session::tests::logged_client;
    use sunrise_items::items::ItemStack;
    use sunrise_protocol::entity_data::{Value, serializer};
    use sunrise_protocol::packets::play::{self, Clientbound as C};

    crate::game::server_side::native_entity_refs::tests::with_client_game(|client| {
        client.with_here(|client, lp| {
            let _server = logged_client(client, lp);
            lp.common.pl.selected = 0;
            lp.common.pl.inventory[0] = Some(ItemStack::new("minecraft:apple", 4));

            // First use starts from DATA_LIVING_ENTITY_FLAGS = 1.
            client
                .handle_packet(
                    lp,
                    C::SetEntityData(play::SetEntityData {
                        id: 7,
                        values: vec![(8, serializer::BYTE, Value::Byte(1))],
                    }),
                )
                .unwrap();
            assert_eq!(lp.common.pl.using, Some((0, 0)));
            assert_eq!(lp.common.pl.use_duration, 32);

            // Advance the first use, then receive USE_ITEM_COMPLETE (entity event 9).
            lp.common.pl.using = Some((0, 31));
            client
                .handle_packet(lp, C::EntityEvent(play::EntityEvent { id: 7, event: 9 }))
                .unwrap();
            assert_eq!(lp.common.pl.using, None);

            // Server stopped and restarted in one tick and resends DATA_LIVING_ENTITY_FLAGS = 1
            // (same value as already stored in the local replica): the client must start use #2.
            client
                .handle_packet(
                    lp,
                    C::SetEntityData(play::SetEntityData {
                        id: 7,
                        values: vec![(8, serializer::BYTE, Value::Byte(1))],
                    }),
                )
                .unwrap();
            assert_eq!(lp.common.pl.using, Some((0, 0)));
            assert_eq!(lp.common.pl.use_duration, 32);
            assert_eq!(
                lp.common
                    .pl
                    .use_start
                    .item
                    .as_ref()
                    .map(|stack| stack.item.as_ref()),
                Some("minecraft:apple")
            );
        });
    });
}
