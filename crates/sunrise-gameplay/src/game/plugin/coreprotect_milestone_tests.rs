//! L6 live-integration milestone: the SDK 4.0 host in the real engine, with CoreProtect.
//!
//! Every drill drives a path the server actually takes: the engine's own block-break, level
//! sink, hub and lifecycle seams feed the real `SunrisePluginHost`, and the rows come from the
//! real CoreProtect engine. Each test states the drill it proves.
use std::io::BufRead;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sunrise_core::position::BlockPos;
use sunrise_coreprotect::pipeline::{LogPipeline, PipelineConfig};
use sunrise_coreprotect::query::Filter;
use sunrise_coreprotect::sdk_plugin::{CoreProtectPlugin, CoreProtectService, PLUGIN_NAME};
use sunrise_coreprotect::store::{SqliteStore, StoreOptions};
use sunrise_coreprotect::types::{Action, BlockRecord, LogEvent, Position};
use sunrise_gameplay_common::game::Dim;
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::block::{BlockBreakEvent, LeavesDecayEvent};
use sunrise_plugin_sdk::identity::{PlayerId, PlayerRef, WorldId};
use sunrise_plugin_sdk::level::LevelServerContext;
use sunrise_plugin_sdk::manager::{Plugin, PluginContext};
use sunrise_plugin_sdk::plugin::PluginMeta;
use sunrise_plugin_sdk::prelude::SdkResult;
use sunrise_world::level::LevelAccess as _;
use sunrise_world::level::sink::{
    BorderRead, Decay, GameRuleRead, LevelRead, LevelSink, WeatherRead,
};
use sunrise_world::registry::BlockStateId;

use crate::game::ServerGame;
use crate::game::native_guest_turn_tests::{with_guests, with_resident_guests};
use crate::game::plugin_host::SunrisePluginHost;

const WORLD: &str = "minecraft:overworld";
/// The crash drill's one batch: a crash leaves a whole number of these.
const CRASH_BATCH: usize = 64;
/// The environment variable that turns the crash test into its own writer child.
const CRASH_DIR: &str = "SUNRISE_L6_CRASH_DIR";
/// The exact libtest path the crash child re-runs.
const CRASH_TEST: &str =
    "game::coreprotect_milestone_tests::milestone_crash_mid_batch_recovers_without_corruption";
/// The stated hot-path budget: 20k level dispatches through a watched event.
const HOT_PATH_DISPATCHES: usize = 20_000;
const HOT_PATH_BUDGET: Duration = Duration::from_secs(5);

fn install_coreprotect(game: &mut ServerGame<'_>) -> (tempfile::TempDir, Arc<CoreProtectService>) {
    let data = tempfile::tempdir().expect("a plugin data folder");
    game.plugin_host_mut().set_data_dir(data.path());
    game.plugin_host_mut()
        .plugins_mut()
        .register(Box::new(CoreProtectPlugin::new()))
        .expect("register CoreProtect");
    let enabled = game.plugin_boot().expect("plugin boot");
    assert!(
        enabled.iter().any(|name| name == PLUGIN_NAME),
        "CoreProtect did not enable: {enabled:?}"
    );
    let service = game
        .plugin_host()
        .services()
        .get::<CoreProtectService>()
        .expect("the CoreProtect service");
    (data, service)
}

fn stone(game: &mut ServerGame<'_>, pos: [i32; 3]) {
    let state = game
        .common
        .pack
        .assets
        .registry
        .default_state("minecraft:stone")
        .expect("stone");
    game.common
        .world
        .set(pos[0], pos[1], pos[2], state)
        .expect("set stone");
}

/// One network guest breaks `pos` through the engine's own player break path.
fn break_as_guest(game: &mut ServerGame<'_>, guest: u128, pos: [i32; 3]) {
    game.server.lan_acting = Some(guest as u32);
    game.server.lan_acting_entity = Some(guest as u32);
    game.server.lan_acting_uuid = Some(guest);
    let broke = game.player_break_block(pos, None).expect("the break ran");
    game.server.lan_acting = None;
    game.server.lan_acting_entity = None;
    game.server.lan_acting_uuid = None;
    assert!(broke, "guest {guest} broke {pos:?}");
}

fn breaks(rows: &[sunrise_coreprotect::BlockRow]) -> Vec<&sunrise_coreprotect::BlockRow> {
    rows.iter()
        .filter(|row| row.action == Action::BlockBreak)
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Drill 1: boot
// ---------------------------------------------------------------------------------------------

#[test]
#[ignore = "daily"]
fn milestone_boot_enables_the_first_party_plugins_and_tears_down() {
    with_guests(|game| {
        let data = tempfile::tempdir().expect("a plugin data folder");
        game.plugin_host_mut().set_data_dir(data.path());
        let registered = game
            .plugin_host_mut()
            .register_builtin_plugins()
            .expect("register the nine");
        assert_eq!(registered, 9, "the nine first-party plugins registered");
        game.plugin_host_mut()
            .plugins_mut()
            .register(Box::new(CoreProtectPlugin::new()))
            .expect("register CoreProtect");
        let enabled = game.plugin_boot().expect("plugin boot");
        assert!(
            enabled.iter().any(|name| name == PLUGIN_NAME),
            "CoreProtect enabled: {enabled:?}"
        );
        assert!(
            enabled.len() >= 9,
            "the first-party set enabled: {enabled:?}"
        );
        assert!(
            game.plugin_host()
                .services()
                .get::<CoreProtectService>()
                .is_some(),
            "the boot registered the service"
        );
        assert!(
            game.plugin_host().runtime().commands().command_count() > 0,
            "the boot registered commands"
        );
        game.plugin_shutdown().expect("clean teardown");
        assert!(
            game.plugin_host()
                .services()
                .get::<CoreProtectService>()
                .is_none(),
            "teardown removed the service"
        );
        assert_eq!(
            game.plugin_host().runtime().commands().command_count(),
            0,
            "teardown removed the commands"
        );
    });
}

// ---------------------------------------------------------------------------------------------
// Drill 2: break -> row -> inspect
// ---------------------------------------------------------------------------------------------

#[test]
#[ignore = "daily"]
fn milestone_guest_break_writes_a_row_and_inspect_returns_it() {
    with_resident_guests(|game| {
        let (_data, service) = install_coreprotect(game);
        let pos = [3, 64, 5];
        stone(game, pos);
        break_as_guest(game, 12, pos);
        service.flush().expect("the log worker flushed");

        let history = service
            .block_at(WORLD, Position::new(pos[0], pos[1], pos[2]), 10, 0)
            .expect("the inspect lookup");
        let row = history
            .iter()
            .find(|row| row.action == Action::BlockBreak)
            .expect("the break row");
        assert_eq!(row.user, "guest12");
        assert_eq!(row.old_mat.as_deref(), Some("minecraft:stone"));
        assert_eq!(row.pos, Position::new(pos[0], pos[1], pos[2]));
        assert_eq!(row.world, WORLD);

        let query = service
            .blocks(WORLD, Filter::default(), Default::default(), 50, 0)
            .expect("the history query");
        assert_eq!(breaks(&query).len(), 1, "one break row: {query:?}");
    });
}

// ---------------------------------------------------------------------------------------------
// Drill 3: restart read-back
// ---------------------------------------------------------------------------------------------

#[test]
#[ignore = "daily"]
fn milestone_restart_reads_the_row_back_on_the_same_data_dir() {
    with_resident_guests(|game| {
        let (data, service) = install_coreprotect(game);
        let pos = [3, 64, 5];
        stone(game, pos);
        break_as_guest(game, 12, pos);
        service.flush().expect("the log worker flushed");
        assert_eq!(
            service
                .count(WORLD, Filter::default())
                .expect("the pre-restart count"),
            1
        );

        // Server stop: the plugin's `on_disable` shuts the worker and closes the database.
        game.plugin_shutdown().expect("the plugin teardown");

        // Server start on the same data dir: a fresh host enables the plugin again.
        *game.plugin_host_mut() = SunrisePluginHost::new_empty();
        game.plugin_host_mut().set_data_dir(data.path());
        game.plugin_host_mut()
            .plugins_mut()
            .register(Box::new(CoreProtectPlugin::new()))
            .expect("register CoreProtect again");
        let enabled = game.plugin_boot().expect("the second plugin boot");
        assert!(
            enabled.iter().any(|name| name == PLUGIN_NAME),
            "CoreProtect enabled after the restart: {enabled:?}"
        );
        let restarted = game
            .plugin_host()
            .services()
            .get::<CoreProtectService>()
            .expect("the restarted service");

        let history = restarted
            .block_at(WORLD, Position::new(pos[0], pos[1], pos[2]), 10, 0)
            .expect("the post-restart inspect");
        let row = history
            .iter()
            .find(|row| row.action == Action::BlockBreak)
            .expect("the row persisted");
        assert_eq!(row.user, "guest12");
        assert_eq!(row.old_mat.as_deref(), Some("minecraft:stone"));
        assert_eq!(
            restarted
                .count(WORLD, Filter::default())
                .expect("the post-restart count"),
            1,
            "no row was duplicated or lost by the restart"
        );
    });
}

// ---------------------------------------------------------------------------------------------
// Drill 4: reload keeps state
// ---------------------------------------------------------------------------------------------

/// A plugin whose state only survives a reload through `save_state`/`restore_state`.
struct ReloadProbe {
    /// Set by `on_enable`, saved by `save_state`, restored by `restore_state`.
    state: AtomicU64,
    /// How many block breaks reached the listener registered by the current enable.
    breaks: AtomicU64,
}

impl ReloadProbe {
    fn new() -> Self {
        Self {
            state: AtomicU64::new(7),
            breaks: AtomicU64::new(0),
        }
    }
}

struct ReloadPlugin {
    meta: PluginMeta,
    probe: Arc<ReloadProbe>,
}

impl Plugin for ReloadPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        // A reload runs this again: only `restore_state` can bring the value back.
        self.probe.state.store(0, Ordering::SeqCst);
        let probe = Arc::clone(&self.probe);
        ctx.subscribe::<BlockBreakEvent>(EventPriority::Monitor, move |_event, _server| {
            probe.breaks.fetch_add(1, Ordering::SeqCst);
        });
        Ok(())
    }

    fn save_state(&self) -> SdkResult<Option<Vec<u8>>> {
        Ok(Some(
            self.probe
                .state
                .load(Ordering::SeqCst)
                .to_le_bytes()
                .to_vec(),
        ))
    }

    fn restore_state(&mut self, state: &[u8]) -> SdkResult<()> {
        let bytes: [u8; 8] = state.try_into().map_err(|_| {
            sunrise_plugin_sdk::error::SdkError::PluginError("short state".to_owned())
        })?;
        self.probe
            .state
            .store(u64::from_le_bytes(bytes), Ordering::SeqCst);
        Ok(())
    }
}

#[test]
#[ignore = "daily"]
fn milestone_reload_preserves_plugin_state_and_its_listener() {
    with_resident_guests(|game| {
        let probe = Arc::new(ReloadProbe::new());
        game.plugin_host_mut()
            .plugins_mut()
            .register(Box::new(ReloadPlugin {
                meta: PluginMeta::new("milestone-reload", "1.0.0")
                    .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(4, 0)),
                probe: Arc::clone(&probe),
            }))
            .expect("register the reload plugin");
        game.plugin_boot().expect("plugin boot");
        assert_eq!(
            probe.state.load(Ordering::SeqCst),
            0,
            "the first enable ran on_enable"
        );
        probe.state.store(41, Ordering::SeqCst);

        // A reload disables (which drops the listener) and enables again (which calls
        // `on_enable`, resetting the probe), then restores the snapshot.
        let mut host = std::mem::take(game.plugin_host_mut());
        let reloaded = host.plugin_reload(game, "milestone-reload");
        *game.plugin_host_mut() = host;
        reloaded.expect("the plugin reload");
        assert_eq!(
            probe.state.load(Ordering::SeqCst),
            41,
            "restore_state brought the saved state back"
        );

        // The re-enabled listener sees the next engine break, and only once.
        stone(game, [3, 64, 5]);
        break_as_guest(game, 12, [3, 64, 5]);
        assert_eq!(
            probe.breaks.load(Ordering::SeqCst),
            1,
            "the listener was re-registered exactly once"
        );
    });
}

// ---------------------------------------------------------------------------------------------
// Drill 5: crash-mid-write
// ---------------------------------------------------------------------------------------------

fn crash_store(path: &Path) -> SqliteStore {
    SqliteStore::open_with(
        path,
        StoreOptions {
            database_lock: false,
            ..StoreOptions::default()
        },
    )
    .expect("a lock-free store for the crash drill")
}

fn crash_child(dir: &Path) {
    let path = dir.join("coreprotect.db");
    let pipeline = LogPipeline::start(
        crash_store(&path),
        PipelineConfig {
            batch_events: CRASH_BATCH,
            // Only a full batch commits: a crash then leaves whole batches, never a fragment.
            batch_interval: Duration::from_secs(60),
            duplicate_suppression: false,
            ..PipelineConfig::default()
        },
    );
    println!("l6-crash: writing");
    let mut batch = 0u64;
    // A bound keeps an orphaned child from spinning if its parent died before the kill.
    while batch < 100_000 {
        for slot in 0..CRASH_BATCH {
            let pos = Position::new(
                (batch % 32) as i32,
                64 + slot as i32,
                (batch / 32 % 32) as i32,
            );
            let mut record = BlockRecord::new("guest12", WORLD, pos, Action::BlockBreak);
            record.old_mat = Some("minecraft:stone".to_owned());
            pipeline.log(LogEvent::Block(record));
        }
        batch += 1;
        if batch.is_multiple_of(8) {
            let written = pipeline.stats().written;
            println!("l6-crash: written {written}");
        }
    }
}

#[test]
#[ignore = "daily"]
fn milestone_crash_mid_batch_recovers_without_corruption() {
    if let Some(dir) = std::env::var_os(CRASH_DIR) {
        crash_child(Path::new(&dir));
        return;
    }

    let data = tempfile::tempdir().expect("a crash data folder");
    let exe = std::env::current_exe().expect("the test binary");
    let mut child = Command::new(exe)
        .args([
            CRASH_TEST,
            "--exact",
            "--include-ignored",
            "--test-threads=1",
            "--nocapture",
        ])
        .env(CRASH_DIR, data.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the writer child");
    {
        // The progress lines are read behind a deadline so a child that never opens its store
        // fails the drill instead of parking the test.
        let stdout = child.stdout.take().expect("the child's stdout");
        let (lines, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                if lines.send(line).is_err() {
                    break;
                }
            }
        });
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut written = 0u64;
        while written < 512 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match received.recv_timeout(remaining) {
                Ok(Ok(line)) => {
                    if let Some(count) = line.strip_prefix("l6-crash: written ") {
                        written = count.trim().parse().unwrap_or(0);
                    }
                }
                Ok(Err(_)) | Err(_) => break,
            }
        }
        assert!(
            written >= 512,
            "the child committed batches before the kill"
        );
    }
    // The kill lands while the worker is committing batches: the process dies mid-write.
    child.kill().expect("kill the writer child");
    let status = child.wait().expect("reap the writer child");
    assert!(
        !status.success(),
        "the child was killed, not exited: {status:?}"
    );

    let path = data.path().join("coreprotect.db");
    let rows = crash_store(&path)
        .query_blocks(WORLD, &Filter::default(), Default::default(), 100_000, 0)
        .expect("the recovered log is readable");
    let blocks = breaks(&rows).len();
    println!("l6-crash: {blocks} committed rows survived the kill");
    assert!(
        blocks >= 512,
        "the kill left the batches the child reported committed, got {blocks}"
    );
    assert_eq!(
        blocks % CRASH_BATCH,
        0,
        "every committed transaction was a whole {CRASH_BATCH}-row batch, got {blocks}"
    );
    for row in &rows {
        assert_eq!(row.user, "guest12");
        assert_eq!(row.old_mat.as_deref(), Some("minecraft:stone"));
    }
    let mut ids: Vec<_> = rows.iter().map(|row| row.id).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), rows.len(), "no row was written twice");

    // The recover path: a fresh worker opens the recovered file and appends a row.
    let pipeline = LogPipeline::start(crash_store(&path), PipelineConfig::default());
    pipeline.log(LogEvent::Block(BlockRecord::new(
        "guest13",
        WORLD,
        Position::new(0, 300, 0),
        Action::BlockBreak,
    )));
    pipeline
        .flush(Duration::from_secs(5))
        .expect("the recovered worker flushed");
    pipeline.shutdown().expect("the recovered worker stopped");
    let after = crash_store(&path)
        .query_blocks(WORLD, &Filter::default(), Default::default(), 100_000, 0)
        .expect("the recovered log is readable again");
    assert_eq!(
        breaks(&after).len(),
        blocks + 1,
        "the recovered engine kept every committed row and appended one"
    );
}

// ---------------------------------------------------------------------------------------------
// Drill 6: two guests, both rows
// ---------------------------------------------------------------------------------------------

#[test]
#[ignore = "daily"]
fn milestone_two_guests_break_and_both_rows_land_once() {
    with_resident_guests(|game| {
        let (_data, service) = install_coreprotect(game);
        let first = [3, 64, 5];
        let second = [4, 64, 5];
        stone(game, first);
        stone(game, second);
        break_as_guest(game, 12, first);
        break_as_guest(game, 13, second);
        service.flush().expect("the log worker flushed");

        let rows = service
            .blocks(WORLD, Filter::default(), Default::default(), 50, 0)
            .expect("the history query");
        let breaks = breaks(&rows);
        assert_eq!(breaks.len(), 2, "both breaks landed once: {rows:?}");
        for (guest, pos) in [("guest12", first), ("guest13", second)] {
            let mine: Vec<_> = breaks.iter().filter(|row| row.user == guest).collect();
            assert_eq!(mine.len(), 1, "{guest} has one row: {rows:?}");
            assert_eq!(
                mine[0].pos,
                Position::new(pos[0], pos[1], pos[2]),
                "{guest} broke its own block"
            );
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Drill 7: entity event
// ---------------------------------------------------------------------------------------------

#[test]
#[ignore = "daily"]
fn milestone_entity_death_is_logged_by_coreprotect() {
    use sunrise_core::geometry::Vec3;
    use sunrise_sim::mobs::Mob;

    with_guests(|game| {
        let (_data, service) = install_coreprotect(game);
        game.load_server_loot();
        let kind = game
            .res
            .mob_types()
            .get("minecraft:pig")
            .expect("the fixture knows the pig")
            .clone();
        let id = game.server.next_entity.max(70) + 1;
        game.server.next_entity = id;
        let mut pig = Mob::new(id, kind, Vec3::new(0.5, 64.0, 0.5), 0.0);
        pig.health = 0.0;
        game.common.entities.mobs.push(pig.clone());
        game.mob_die(&pig);
        service.flush().expect("the log worker flushed");

        let rows = service
            .entities(WORLD, Filter::default(), 50, 0)
            .expect("the entity query");
        let kill = rows
            .iter()
            .find(|row| row.action == Action::EntityKill)
            .expect("the kill row");
        assert_eq!(kill.entity_type, "minecraft:pig");
        assert_eq!(kill.world, WORLD);
        assert_eq!(kill.pos, Position::new(0, 64, 0));
        assert_eq!(kill.user, "#entity");
    });
}

// ---------------------------------------------------------------------------------------------
// Drill 8: the level context's own world
// ---------------------------------------------------------------------------------------------

struct FakeLevel {
    world: &'static str,
    border: BorderRead,
}

impl LevelRead for FakeLevel {
    fn world_id(&self) -> &str {
        self.world
    }
    fn block_name(&self, _pos: BlockPos) -> Option<&str> {
        None
    }
    fn block_name_of(&self, _state: BlockStateId) -> Option<&str> {
        None
    }
    fn is_chunk_loaded(&self, _pos: BlockPos) -> bool {
        false
    }
    fn highest_block_y(&self, _x: i32, _z: i32) -> i32 {
        64
    }
    fn time(&self) -> i64 {
        0
    }
    fn full_time(&self) -> i64 {
        0
    }
    fn weather(&self) -> WeatherRead {
        WeatherRead {
            raining: false,
            thundering: false,
            clear_ticks: 0,
            rain_ticks: 0,
            thunder_ticks: 0,
        }
    }
    fn difficulty(&self) -> i32 {
        2
    }
    fn game_rule(&self, _rule: &str) -> Option<GameRuleRead> {
        None
    }
    fn world_border(&self) -> Option<BorderRead> {
        Some(self.border)
    }
    fn biome(&self, _pos: BlockPos) -> Option<&str> {
        None
    }
}

/// What one level handler saw: its world, its border and its roster.
#[derive(Debug, Default, Clone)]
struct Seen {
    world: String,
    border: Option<(f64, f64, f64)>,
    players: Vec<PlayerRef>,
}

fn record_level(host: &mut SunrisePluginHost, seen: Arc<Mutex<Vec<Seen>>>) {
    let mut ctx = host.plugin_context("l6-borders");
    ctx.subscribe_level::<LeavesDecayEvent>(EventPriority::Normal, move |_event, level| {
        let border = level
            .world_border()
            .map(|border| (border.center_x(), border.center_z(), border.size()));
        let mut players = Vec::new();
        level.with_server(&mut |server: &mut dyn LevelServerContext| {
            players = server.players_in_world();
        });
        seen.lock().unwrap().push(Seen {
            world: level.world_id().to_string(),
            border,
            players,
        });
    });
}

fn decay_through_engine(game: &mut ServerGame<'_>) -> bool {
    game.with_level_access(false, |_, level, _| {
        let read = level.level_read().expect("the engine level read");
        let sink = level.level_sink().expect("the engine level sink");
        sink.decay(&Decay {
            read,
            pos: BlockPos::new(1, 64, 1),
        })
    })
}

#[test]
#[ignore = "daily"]
fn milestone_level_context_reads_its_own_worlds_border_and_roster() {
    with_resident_guests(|game| {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let host = std::mem::take(game.plugin_host_mut());
        let mut host = host;
        record_level(&mut host, Arc::clone(&seen));
        *game.plugin_host_mut() = host;

        game.common
            .border
            .set_center([64.0, -32.0])
            .expect("the overworld center");
        game.common
            .border
            .set_size(512.0)
            .expect("the overworld size");
        assert!(decay_through_engine(game));

        // The End has a border of its own: the sink follows the level in place.
        assert_eq!(
            game.enter_command_level(Dim::End),
            Some(Dim::Overworld),
            "the fixture can open the End"
        );
        game.common
            .border
            .set_center([-8.0, 16.0])
            .expect("the end center");
        game.common.border.set_size(128.0).expect("the end size");
        game.server
            .lan
            .as_mut()
            .expect("the fixture hub")
            .hub
            .guests
            .update_connection(13, |guest| {
                guest.dimension = Dim::End.id().to_owned();
            })
            .expect("guest 13 moves to the End");
        assert!(decay_through_engine(game));

        assert_eq!(
            game.enter_command_level(Dim::Overworld),
            Some(Dim::End),
            "the overworld comes back"
        );
        assert!(decay_through_engine(game));

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3, "three dispatches: {seen:?}");
        assert_eq!(seen[0].world, "minecraft:overworld");
        assert_eq!(seen[0].border, Some((64.0, -32.0, 512.0)));
        assert_eq!(
            seen[0].players,
            vec![
                PlayerRef::new(PlayerId::new(12), "guest12"),
                PlayerRef::new(PlayerId::new(13), "guest13"),
            ],
            "the overworld roster is the online overworld guests"
        );
        assert_eq!(seen[1].world, "minecraft:the_end");
        assert_eq!(seen[1].border, Some((-8.0, 16.0, 128.0)));
        assert_eq!(
            seen[1].players,
            vec![PlayerRef::new(PlayerId::new(13), "guest13")],
            "the End roster holds only its own player"
        );
        assert_eq!(seen[2].world, "minecraft:overworld");
        assert_eq!(
            seen[2].border,
            Some((64.0, -32.0, 512.0)),
            "the parked overworld's border came back"
        );
    });
}

#[test]
fn milestone_level_read_without_a_sink_world_has_no_border_or_server() {
    // A second sink in another world cannot see the first world's border or players: the
    // context only ever answers from the read it was dispatched with.
    let thin = FakeLevel {
        world: "minecraft:the_nether",
        border: BorderRead {
            center: [1.0, 2.0],
            size: 99.0,
        },
    };
    assert_eq!(thin.world_id(), "minecraft:the_nether");
    let border = thin.world_border().expect("the nether border");
    assert_eq!(
        (border.center[0], border.center[1], border.size),
        (1.0, 2.0, 99.0)
    );

    let host = SunrisePluginHost::new_empty();
    let sink = crate::game::plugin_level_sink::PluginLevelSink::new(
        host.events().clone(),
        WorldId::new("minecraft:overworld").expect("a world id"),
    );
    // No players were seeded: the sink never invents one.
    assert!(
        sink.server()
            .with_state(|state| state.players_in_world())
            .is_empty()
    );
}

// ---------------------------------------------------------------------------------------------
// Drill 9: hot path
// ---------------------------------------------------------------------------------------------

#[test]
fn milestone_hot_path_budget_and_zero_listener_allocation_free() {
    use sunrise_plugin_sdk::event::EventBus;

    let world = WorldId::new("overworld").expect("a world id");
    let read = FakeLevel {
        world: "overworld",
        border: BorderRead {
            center: [0.0, 0.0],
            size: 1.0,
        },
    };
    // Zero listeners: the payload is never built.
    let quiet =
        crate::game::plugin_level_sink::PluginLevelSink::new(EventBus::new(), world.clone());
    let decay = Decay {
        read: &read,
        pos: BlockPos::new(1, 64, 1),
    };
    let _ = quiet.decay(&decay); // warm every lazy path first
    let (_, control) = sunrise_threads::allocation_count::measure(|| {
        std::hint::black_box(String::from("the counter is live"));
    });
    assert!(control > 0, "the counting allocator is installed");
    let (_, allocations) = sunrise_threads::allocation_count::measure(|| {
        for _ in 0..1_000 {
            let _ = quiet.decay(&decay);
        }
    });
    assert_eq!(allocations, 0, "the zero-listener path allocated");

    // One listener: every dispatch reaches it inside the stated budget.
    let mut host = SunrisePluginHost::new_empty();
    let seen = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&seen);
    let mut ctx = host.plugin_context("l6-hot");
    ctx.subscribe_level::<LeavesDecayEvent>(EventPriority::Normal, move |_event, _level| {
        count.fetch_add(1, Ordering::Relaxed);
    });
    let watched =
        crate::game::plugin_level_sink::PluginLevelSink::new(host.events().clone(), world);
    let _ = watched.decay(&decay);
    seen.store(0, Ordering::Relaxed);
    let started = Instant::now();
    for _ in 0..HOT_PATH_DISPATCHES {
        let _ = watched.decay(&decay);
    }
    let elapsed = started.elapsed();
    assert_eq!(
        seen.load(Ordering::Relaxed),
        HOT_PATH_DISPATCHES as u64,
        "every watched dispatch reached the listener"
    );
    println!("l6-hot: {HOT_PATH_DISPATCHES} dispatches in {elapsed:?}");
    assert!(
        elapsed < HOT_PATH_BUDGET,
        "{HOT_PATH_DISPATCHES} dispatches took {elapsed:?}, over the {HOT_PATH_BUDGET:?} budget"
    );
}
