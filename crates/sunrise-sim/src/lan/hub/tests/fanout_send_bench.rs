//! Opt-in fanout benchmark: shared bodies against per-receiver clones.

use super::*;
use crate::lan::guest::Guest;
use crate::lan::{Holding, Joined, PlayerSender, TestSlab};
use crate::raw_payloads::Transport;
use std::sync::atomic::AtomicI32;
use std::time::Instant;
use sunrise_protocol::packets::configuration::ClientInformation;
use sunrise_protocol::viewed_levels::Level;

#[derive(Clone, Copy)]
enum Op {
    InLevel,
    Near,
    Holders,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Variant {
    Before,
    After,
}

impl Variant {
    fn other(self) -> Self {
        match self {
            Self::Before => Self::After,
            Self::After => Self::Before,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::After => "after",
        }
    }
}

struct Case {
    name: &'static str,
    guests: usize,
    body_len: usize,
    op: Op,
}

struct Prepared {
    packet: Option<C>,
    holders: Vec<(usize, Option<Level>)>,
}

struct BenchScene {
    hub: Hub,
    slab: TestSlab,
    level: HubLevelId,
}

fn packet_of_len(len: usize) -> C {
    let id = sunrise_protocol::ids::play::clientbound::TICKING_STATE;
    let head = raw(id, Vec::new()).encode().len();
    assert!(head < len);
    raw(id, vec![0x5a; len - head])
}

fn bench_scene(guests: usize) -> BenchScene {
    let (mut hub, _rx, mut slab) = hub_with_sync(SyncData::empty());
    for i in 0..guests {
        let (sender, _inspect) = PlayerSender::payload_executor_test_sender(Transport::empty());
        if i == 0 {
            hub.guests.update(0, |g| {
                g.sender = sender;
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
                sender,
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
    }
    let level = super::overworld(&hub);
    BenchScene { hub, slab, level }
}

fn run_side(scene: &mut BenchScene, case: &Case, prep: &Prepared, variant: Variant) {
    match case.op {
        Op::InLevel => {
            let packet = prep.packet.as_ref().expect("packet");
            match variant {
                Variant::Before => {
                    let body = packet.encode();
                    for g in scene
                        .hub
                        .guests
                        .simulation_iter()
                        .filter(|g| g.watches_level("minecraft:overworld"))
                    {
                        g.sender.send(body.clone());
                    }
                }
                Variant::After => {
                    scene.hub.broadcast_in_level("minecraft:overworld", packet);
                }
            }
        }
        Op::Near => {
            let packet = prep.packet.as_ref().expect("packet");
            let at = [0.5, 64.0, 0.5];
            let range = 64.0;
            match variant {
                Variant::Before => {
                    let body = packet.encode();
                    for g in scene
                        .hub
                        .guests
                        .iter()
                        .filter(|g| scene.hub.here(scene.level, g))
                    {
                        let position = scene
                            .slab
                            .body_view(g.player)
                            .expect("body record")
                            .body
                            .position();
                        if crate::lan::containers::within_range(at, position, range) {
                            g.sender.send(body.clone());
                        }
                    }
                }
                Variant::After => {
                    scene
                        .hub
                        .broadcast_near(scene.level, at, range, packet, None, &scene.slab);
                }
            }
        }
        Op::Holders => {
            let body = vec![0x5au8; case.body_len];
            match variant {
                Variant::Before => {
                    for &(i, _) in &prep.holders {
                        scene.hub.guests[i].sender.send(body.to_vec());
                    }
                }
                Variant::After => {
                    scene.hub.send_to_holders(scene.level, &prep.holders, body);
                }
            }
        }
    }
}

fn clear_queued(scene: &BenchScene) {
    for g in scene.hub.guests.iter() {
        g.sender.test_clear_queued();
    }
}

fn sorted(xs: &[u64]) -> Vec<u64> {
    let mut v = xs.to_vec();
    v.sort_unstable();
    v
}

fn median(xs: &[u64]) -> u64 {
    let v = sorted(xs);
    let mid = v.len() / 2;
    if v.len().is_multiple_of(2) {
        v[mid - 1] / 2 + v[mid] / 2 + (v[mid - 1] % 2 + v[mid] % 2) / 2
    } else {
        v[mid]
    }
}

fn percentile(xs: &[u64], p: usize) -> u64 {
    let v = sorted(xs);
    v[(v.len() - 1) * p / 100]
}

#[test]
#[ignore = "performance measurement; requires SUNRISE_SEND_BENCH=1 on an idle machine"]
fn fanout_send_benchmark() {
    if std::env::var("SUNRISE_SEND_BENCH").as_deref() != Ok("1") {
        eprintln!("Not measuring: explicitly set SUNRISE_SEND_BENCH=1 on an idle machine.");
        return;
    }
    let cases = [
        Case {
            name: "broadcast_in_level",
            guests: 100,
            body_len: 64,
            op: Op::InLevel,
        },
        Case {
            name: "broadcast_in_level",
            guests: 100,
            body_len: 256,
            op: Op::InLevel,
        },
        Case {
            name: "broadcast_in_level",
            guests: 250,
            body_len: 64,
            op: Op::InLevel,
        },
        Case {
            name: "broadcast_in_level",
            guests: 250,
            body_len: 256,
            op: Op::InLevel,
        },
        Case {
            name: "broadcast_near",
            guests: 100,
            body_len: 64,
            op: Op::Near,
        },
        Case {
            name: "broadcast_near",
            guests: 100,
            body_len: 256,
            op: Op::Near,
        },
        Case {
            name: "broadcast_near",
            guests: 250,
            body_len: 64,
            op: Op::Near,
        },
        Case {
            name: "broadcast_near",
            guests: 250,
            body_len: 256,
            op: Op::Near,
        },
        Case {
            name: "send_to_holders",
            guests: 100,
            body_len: 16 << 10,
            op: Op::Holders,
        },
        Case {
            name: "send_to_holders",
            guests: 250,
            body_len: 16 << 10,
            op: Op::Holders,
        },
    ];
    let mut summaries = Vec::new();
    for case in cases {
        let prep = Prepared {
            packet: matches!(case.op, Op::InLevel | Op::Near).then(|| packet_of_len(case.body_len)),
            holders: if matches!(case.op, Op::Holders) {
                (0..case.guests).map(|i| (i, None)).collect()
            } else {
                Vec::new()
            },
        };
        let mut all_samples = [Vec::new(), Vec::new()];
        let mut allocs = [(0usize, 0usize); 2];
        for round in 0..7u32 {
            let first = if round.is_multiple_of(2) {
                Variant::Before
            } else {
                Variant::After
            };
            for variant in [first, first.other()] {
                let side = match variant {
                    Variant::Before => 0,
                    Variant::After => 1,
                };
                let mut scene = bench_scene(case.guests);
                {
                    let _hold = Holding::start();
                    run_side(&mut scene, &case, &prep, variant);
                }
                clear_queued(&scene);
                let mut samples = Vec::with_capacity(20);
                for _ in 0..20 {
                    let started = Instant::now();
                    {
                        let _hold = Holding::start();
                        run_side(&mut scene, &case, &prep, variant);
                    }
                    samples.push(started.elapsed().as_nanos() as u64);
                    clear_queued(&scene);
                }
                let hold = Holding::start();
                let ((), counts) = sunrise_threads::allocation_probe::measure(|| {
                    run_side(&mut scene, &case, &prep, variant);
                });
                drop(hold);
                clear_queued(&scene);
                allocs[side] = (counts.calls, counts.bytes);
                println!(
                    "FANOUT_BENCH {}",
                    serde_json::json!({
                        "case": case.name,
                        "guests": case.guests,
                        "body_len": case.body_len,
                        "side": variant.name(),
                        "round": round,
                        "samples_ns": samples,
                        "median_ns": median(&samples),
                        "p10_ns": percentile(&samples, 10),
                        "p90_ns": percentile(&samples, 90),
                        "alloc_calls": counts.calls,
                        "alloc_bytes": counts.bytes,
                    })
                );
                all_samples[side].extend(samples);
            }
        }
        for (side, variant) in [(0, Variant::Before), (1, Variant::After)] {
            let samples = &all_samples[side];
            let summary = serde_json::json!({
                "case": case.name,
                "guests": case.guests,
                "body_len": case.body_len,
                "side": variant.name(),
                "rounds": 7,
                "samples": samples.len(),
                "median_ns": median(samples),
                "p10_ns": percentile(samples, 10),
                "p90_ns": percentile(samples, 90),
                "min_ns": sorted(samples)[0],
                "max_ns": sorted(samples)[samples.len() - 1],
                "alloc_calls": allocs[side].0,
                "alloc_bytes": allocs[side].1,
            });
            println!("FANOUT_BENCH_SUMMARY {summary}");
            summaries.push(summary);
        }
    }
    println!("FANOUT_BENCH_TABLE");
    println!(
        "| case | guests | body | side | median ns | p10–p90 ns | alloc calls | alloc bytes |"
    );
    println!("|---|---:|---:|---|---:|---:|---:|---:|");
    for s in summaries {
        println!(
            "| {} | {} | {} | {} | {} | {}–{} | {} | {} |",
            s["case"].as_str().unwrap(),
            s["guests"],
            s["body_len"],
            s["side"].as_str().unwrap(),
            s["median_ns"],
            s["p10_ns"],
            s["p90_ns"],
            s["alloc_calls"],
            s["alloc_bytes"],
        );
    }
}
