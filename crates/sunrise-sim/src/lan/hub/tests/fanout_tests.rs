use super::*;
use crate::lan::guest::Guest;
use crate::lan::{Body, Holding, Joined, PlayerSender, TestSlab, conn::transaction_packets};
use crate::raw_payloads::{Side, Transport};
use std::sync::atomic::AtomicI32;
use sunrise_protocol::connection::Framing;
use sunrise_protocol::packets::configuration::ClientInformation;

struct PooledHub {
    hub: Hub,
    slab: TestSlab,
    senders: Vec<PlayerSender>,
    inspect: Vec<Box<dyn Fn() -> Vec<Vec<u8>>>>,
}

fn pooled_hub(guests: usize) -> PooledHub {
    pooled_hub_with((0..guests).map(|_| Transport::empty()).collect())
}

fn pooled_hub_with(transports: Vec<Arc<Transport>>) -> PooledHub {
    let guests = transports.len();
    let (mut hub, _rx, mut slab) = hub_with_sync(SyncData::empty());
    let mut senders = Vec::with_capacity(guests);
    let mut inspect = Vec::with_capacity(guests);
    for (i, transport) in transports.into_iter().enumerate() {
        let (sender, queued) = PlayerSender::payload_executor_test_sender(transport);
        if i == 0 {
            hub.guests.update(0, |g| {
                g.sender = sender.clone();
                g.max_unacknowledged = 64;
                g.view_distance = 8;
            });
        } else {
            let conn = (i + 1) as u32;
            let pos = [0.5, 64.0, 0.5];
            let key = slab.alloc_at(pos);
            let joined = Joined {
                conn,
                uuid: conn as u128,
                name: format!("Guest{conn}"),
                properties: Vec::new(),
                info: ClientInformation::new(8),
                brand: "vanilla".into(),
                sender: sender.clone(),
                latency: Arc::new(AtomicI32::new(0)),
                address: "127.0.0.1:25565".parse().unwrap(),
                expected: false,
            };
            let mut guest = Guest::new(key, joined, conn as i32, pos, 8);
            guest.placed = true;
            guest.dimension = "minecraft:overworld".into();
            guest.max_unacknowledged = 64;
            hub.guests.push(guest, &mut slab);
        }
        senders.push(sender);
        let queued: Box<dyn Fn() -> Vec<Vec<u8>>> = Box::new(queued);
        inspect.push(queued);
    }
    PooledHub {
        hub,
        slab,
        senders,
        inspect,
    }
}

fn packet_of_len(len: usize) -> C {
    let id = sunrise_protocol::ids::play::clientbound::TICKING_STATE;
    let head = raw(id, Vec::new()).encode().len();
    assert!(head < len);
    raw(id, vec![0x5a; len - head])
}

fn group_transport(with_groups: bool) -> Arc<Transport> {
    let transport = Transport::capture(Side::Server, crate::lan::PAYLOAD_RECORD_OVERHEAD).unwrap();
    let entries: Vec<_> = transport
        .local
        .manifest
        .entries()
        .iter()
        .filter(|entry| with_groups || entry.id() != sunrise_protocol::connection_groups::CHANNEL)
        .cloned()
        .collect();
    transport.accept(&entries).unwrap();
    transport.finish_configuration().unwrap();
    transport
}

#[test]
fn broadcasts_share_one_body_per_packet_and_move_owned_to_a_lone_receiver() {
    let PooledHub {
        mut hub, senders, ..
    } = pooled_hub(4);
    hub.guests.update(3, |g| g.placed = false);
    let first = packet_of_len(64);
    let second = packet_of_len(256);
    let want: Vec<Vec<u8>> = vec![first.encode(), second.encode()];
    {
        let _hold = Holding::start();
        hub.broadcast_in_level("minecraft:overworld", &first);
        hub.broadcast_in_level("minecraft:overworld", &second);
        let held: Vec<_> = senders.iter().map(|s| s.test_held_bodies()).collect();
        assert!(held[3].is_empty(), "unplaced guest stays out of the fanout");
        for bodies in &held[..3] {
            assert_eq!(bodies.len(), 2);
            for (body, expected) in bodies.iter().zip(&want) {
                assert_eq!(&**body, expected.as_slice());
            }
        }
        for message in 0..2 {
            let Body::Shared(first_bytes) = &held[0][message] else {
                panic!("multi-recipient broadcast must share its body");
            };
            for bodies in &held[1..3] {
                let Body::Shared(other) = &bodies[message] else {
                    panic!("multi-recipient broadcast must share its body");
                };
                assert!(Arc::ptr_eq(first_bytes, other));
            }
        }
    }

    let PooledHub { hub, senders, .. } = pooled_hub(1);
    let packet = packet_of_len(256);
    let expected = packet.encode();
    {
        let _hold = Holding::start();
        hub.broadcast_in_level("minecraft:overworld", &packet);
        let held = senders[0].test_held_bodies();
        assert_eq!(held.len(), 1);
        assert!(
            matches!(&held[0], Body::Owned(_)),
            "a lone receiver must keep its body owned, not shared"
        );
        assert_eq!(held[0], expected);
    }
}

#[test]
fn holder_fanout_shares_body_and_groups_while_a_lone_holder_stays_owned() {
    let PooledHub {
        mut hub, senders, ..
    } = pooled_hub(1);
    let level = super::overworld(&hub);
    let mut body = vec![0x33u8; 128];
    body.reserve(100);
    let capacity = body.capacity();
    let before = senders[0].pending.load(Ordering::Relaxed);
    {
        let _hold = Holding::start();
        hub.send_to_holders(level, &[(0, None)], body);
        let held = senders[0].test_held_bodies();
        assert_eq!(held.len(), 1);
        assert!(matches!(&held[0], Body::Owned(_)));
        assert_eq!(
            senders[0].pending.load(Ordering::Relaxed),
            before + crate::lan::io_pool::charge(capacity),
            "a lone holder's owned body keeps its capacity boundary"
        );
    }

    let PooledHub {
        mut hub, senders, ..
    } = pooled_hub(3);
    let level = super::overworld(&hub);
    let mut body = vec![0x44u8; 16 << 10];
    body.reserve(100);
    let len = body.len();
    let before: Vec<_> = senders
        .iter()
        .map(|s| s.pending.load(Ordering::Relaxed))
        .collect();
    {
        let _hold = Holding::start();
        hub.send_to_holders(level, &[(0, None), (1, None), (2, None)], body);
        let held: Vec<_> = senders.iter().map(|s| s.test_held_bodies()).collect();
        let Body::Shared(first) = &held[0][0] else {
            panic!("multi-recipient holder fanout must share its body");
        };
        assert_eq!(first.len(), len);
        for bodies in &held[1..] {
            let Body::Shared(other) = &bodies[0] else {
                panic!("multi-recipient holder fanout must share its body");
            };
            assert!(Arc::ptr_eq(first, other));
        }
        for (i, sender) in senders.iter().enumerate() {
            assert_eq!(
                sender.pending.load(Ordering::Relaxed),
                before[i] + crate::lan::io_pool::charge(len),
                "shared body is charged at its length per receiver"
            );
        }
    }

    let transports = vec![
        group_transport(true),
        group_transport(true),
        group_transport(false),
    ];
    let PooledHub {
        mut hub, senders, ..
    } = pooled_hub_with(transports);
    let level = super::overworld(&hub);
    let body = vec![0x55u8; 1024];
    let group = vec![0x66u8; 32];
    {
        let _hold = Holding::start();
        hub.send_to_holders_grouped(
            level,
            &[(0, None), (1, None), (2, None)],
            body,
            vec![group],
            None,
        );
        let h0 = senders[0].test_held_bodies();
        let h1 = senders[1].test_held_bodies();
        let h2 = senders[2].test_held_bodies();
        assert_eq!((h0.len(), h1.len(), h2.len()), (4, 4, 1));
        let [start0, body0, group0, end0] = h0.as_slice() else {
            unreachable!()
        };
        let delimiter = C::BundleDelimiter(sunrise_protocol::packets::Empty).encode();
        assert_eq!(&**start0, delimiter.as_slice());
        assert_eq!(body0.len(), 1024);
        assert_eq!(&**end0, delimiter.as_slice());
        assert_eq!(group0.len(), 32);
        let Body::Shared(start) = start0 else {
            panic!("multi-recipient bundle delimiter must be shared");
        };
        let Body::Shared(body_shared) = body0 else {
            panic!("multi-recipient body must be shared");
        };
        let Body::Shared(group_shared) = group0 else {
            panic!("multi-recipient group must be shared");
        };
        let Body::Shared(end) = end0 else {
            panic!("multi-recipient bundle delimiter must be shared");
        };
        assert!(Arc::ptr_eq(start, end));
        let Body::Shared(unnegotiated_body) = &h2[0] else {
            panic!("unnegotiated holder gets the shared vanilla body");
        };
        assert!(Arc::ptr_eq(body_shared, unnegotiated_body));
        let [start1, body1, group1, end1] = h1.as_slice() else {
            unreachable!()
        };
        for (other, expected) in [
            (start1, start),
            (body1, body_shared),
            (group1, group_shared),
            (end1, start),
        ] {
            let Body::Shared(bytes) = other else {
                panic!("negotiated holder must share bundled bodies");
            };
            assert!(Arc::ptr_eq(bytes, expected));
        }
    }
}

#[test]
fn shared_and_owned_bodies_frame_identically_compressed_or_not() {
    let PooledHub { hub, senders, .. } = pooled_hub(2);
    let packet = packet_of_len(2048);
    let reference = packet.encode();
    {
        let _hold = Holding::start();
        hub.broadcast_in_level("minecraft:overworld", &packet);
        let held: Vec<_> = senders.iter().map(|s| s.test_held_bodies()).collect();
        for bodies in &held {
            let Body::Shared(shared) = &bodies[0] else {
                panic!("expected shared broadcast body");
            };
            assert_eq!(&**shared, reference.as_slice());
            for framing in [
                Framing::Memory,
                Framing::Network(None),
                Framing::Network(Some(64)),
                Framing::Network(Some(256)),
            ] {
                assert_eq!(
                    framing.contents(shared).unwrap(),
                    framing.contents(&reference).unwrap(),
                    "framing {framing:?}"
                );
            }
        }
    }
}

#[test]
fn chunk_batch_columns_are_shared_once_between_recipients() {
    let PooledHub {
        mut hub,
        mut slab,
        senders,
        ..
    } = pooled_hub(2);
    hub.guests.update_all(|g| {
        g.max_unacknowledged = 64;
        g.view_distance = 8;
        g.batch_quota = 0.0;
    });
    hub.ticks = 10;
    let mut world = World::new(sunrise_world::registry::BlockStateId(0), 0);
    for cz in -1..=1 {
        for cx in -1..=1 {
            let mut chunk = crate::chunk::Chunk::empty(cx, cz);
            chunk.lit = true;
            world.chunks.insert((cx, cz), Arc::new(chunk));
        }
    }
    let level = super::overworld(&hub);
    let mut next_entity = 10;
    let border = crate::worldborder::WorldBorder::default();
    let ctx = TickCtx {
        level,
        game_time: 0,
        sea_level: 63,
        world: &mut world,
        next_entity: &mut next_entity,
        spawn: [0.5, 64.0, 0.5],
        spawn_angle: [0.0; 2],
        spawn_dimension: "minecraft:overworld",
        difficulty: 2,
        difficulty_locked: false,
        clock_rate: 1.0,
        tick_rate: 20.0,
        tick_frozen: false,
        tick_steps: Default::default(),
        collision: None,
        border: &border,
        streaming: None,
        ticking: None,
    };
    let hold = Holding::start();
    hub.update_chunks(&ctx, &mut slab);
    hub.send_chunk_batches(
        ctx.level,
        &*ctx.world,
        ctx.streaming,
        ctx.ticking.as_ref(),
        &mut slab,
    );
    let held0 = senders[0].test_held_bodies();
    let held1 = senders[1].test_held_bodies();
    let shared0: Vec<_> = held0
        .iter()
        .filter_map(|body| match body {
            Body::Shared(bytes) => Some(bytes.clone()),
            _ => None,
        })
        .collect();
    let shared1: Vec<_> = held1
        .iter()
        .filter_map(|body| match body {
            Body::Shared(bytes) => Some(bytes.clone()),
            _ => None,
        })
        .collect();
    assert!(
        !shared0.is_empty(),
        "shared chunk columns must reach both guests"
    );
    assert_eq!(shared0.len(), shared1.len());
    for (a, b) in shared0.iter().zip(&shared1) {
        assert!(Arc::ptr_eq(a, b));
    }
    drop(hold);
}

#[test]
fn shared_fanout_transactions_commit_and_roll_back_per_receiver() {
    let PooledHub { hub, senders, .. } = pooled_hub(2);
    let packet = packet_of_len(64);
    let before: Vec<_> = senders
        .iter()
        .map(|s| s.pending.load(Ordering::Relaxed))
        .collect();
    let hold = Holding::start();
    let scope = transaction_packets::Scope::begin();
    hub.broadcast_in_level("minecraft:overworld", &packet);
    for (i, sender) in senders.iter().enumerate() {
        assert!(sender.pending.load(Ordering::Relaxed) > before[i]);
        assert!(sender.test_held_bodies().is_empty());
    }
    drop(scope);
    for (i, sender) in senders.iter().enumerate() {
        assert_eq!(sender.pending.load(Ordering::Relaxed), before[i]);
        assert!(sender.test_held_bodies().is_empty());
    }

    let scope = transaction_packets::Scope::begin();
    hub.broadcast_in_level("minecraft:overworld", &packet);
    scope.finish().unwrap().publish();
    let held: Vec<_> = senders.iter().map(|s| s.test_held_bodies()).collect();
    let Body::Shared(first) = &held[0][0] else {
        panic!("committed broadcast body must be shared");
    };
    let Body::Shared(second) = &held[1][0] else {
        panic!("committed broadcast body must be shared");
    };
    assert!(Arc::ptr_eq(first, second));
    assert_eq!(&**first, packet.encode().as_slice());
    drop(hold);
}

#[test]
fn shared_fanout_over_the_hold_threshold_flushes_each_receiver_in_order() {
    let PooledHub {
        mut hub,
        senders,
        inspect,
        ..
    } = pooled_hub(2);
    let level = super::overworld(&hub);
    let body = vec![0x77u8; crate::lan::io_pool::HELD_FLUSH + 4096];
    let expected = body.clone();
    let before: Vec<_> = senders
        .iter()
        .map(|s| s.pending.load(Ordering::Relaxed))
        .collect();
    let hold = Holding::start();
    hub.send_to_holders(level, &[(0, None), (1, None)], body);
    for (i, sender) in senders.iter().enumerate() {
        assert!(sender.held_is_empty(), "the held prefix must flush");
        assert_eq!(
            sender.pending.load(Ordering::Relaxed),
            before[i] + crate::lan::io_pool::charge(expected.len())
        );
        assert_eq!(inspect[i](), vec![expected.clone()]);
    }
    drop(hold);
}

#[test]
fn send_to_each_keeps_duplicates_and_excludes_missing_connections() {
    let PooledHub { hub, senders, .. } = pooled_hub(2);
    let packet = packet_of_len(64);
    let expected = packet.encode();
    {
        let _hold = Holding::start();
        hub.send_to_each(&[1, 99, 1, 2], &packet);
        let held0 = senders[0].test_held_bodies();
        let held1 = senders[1].test_held_bodies();
        assert_eq!(held0.len(), 2);
        assert_eq!(held1.len(), 1);
        for bodies in [&held0, &held1] {
            for body in bodies {
                assert_eq!(&**body, expected.as_slice());
            }
        }
        let Body::Shared(a) = &held0[0] else {
            panic!("duplicate recipients share their body");
        };
        let Body::Shared(b) = &held0[1] else {
            panic!("duplicate recipients share their body");
        };
        assert!(Arc::ptr_eq(a, b));
    }
}
