//! Persistent offline name -> UUID index.
//!
//! One lowercase name per line in the plugin data dir, so a name still resolves through
//! `offline_player_by_name` after a restart. The index is a last-seen cache, not an authority:
//! a corrupt line costs that one name, never the boot.
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::lifecycle::PluginLogger;

/// File name inside the plugin data dir.
const INDEX_FILE: &str = "player_index.txt";
/// Logger channel for index diagnostics.
const INDEX_OWNER: &str = "player-index";

/// The last UUID each name joined with, keyed by lowercase name.
pub struct PlayerIndex {
    dir: PathBuf,
    players: BTreeMap<String, PlayerId>,
}

impl PlayerIndex {
    /// Reads the index under `dir`.
    ///
    /// A missing file is an empty index. An unreadable file or a malformed line is logged and
    /// skipped, so one bad line never aborts a boot.
    pub fn load(dir: &Path, logger: &dyn PluginLogger) -> Self {
        let mut index = Self {
            dir: dir.to_path_buf(),
            players: BTreeMap::new(),
        };
        let path = index.path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return index,
            Err(error) => {
                logger.warn(
                    INDEX_OWNER,
                    &format!("could not read {}: {error}", path.display()),
                );
                return index;
            }
        };
        for (number, line) in text.lines().enumerate() {
            match parse_line(line) {
                Some((name, id)) => {
                    index.players.insert(name, id);
                }
                None => logger.warn(
                    INDEX_OWNER,
                    &format!(
                        "ignoring malformed line {} of {}: {line:?}",
                        number + 1,
                        path.display()
                    ),
                ),
            }
        }
        index
    }

    /// Every indexed name, in name order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, PlayerId)> + '_ {
        self.players.iter().map(|(name, id)| (name.as_str(), *id))
    }

    /// Records a join, keeping exactly one line per name.
    ///
    /// The file is rewritten whole, so a name that joined with a new UUID overwrites its old
    /// line instead of growing the file. An I/O failure is logged, never propagated: the join
    /// itself must still succeed.
    pub fn record(&mut self, name: &str, id: PlayerId, logger: &dyn PluginLogger) {
        let name = name.to_ascii_lowercase();
        if name.is_empty() {
            logger.warn(INDEX_OWNER, "ignoring a join with an empty name");
            return;
        }
        self.players.insert(name, id);
        if let Err(error) = self.write() {
            logger.warn(
                INDEX_OWNER,
                &format!("could not write {}: {error}", self.path().display()),
            );
        }
    }

    fn path(&self) -> PathBuf {
        self.dir.join(INDEX_FILE)
    }

    fn write(&self) -> std::io::Result<()> {
        let mut body = String::new();
        for (name, id) in &self.players {
            let _ = writeln!(body, "{name} {id}");
        }
        std::fs::create_dir_all(&self.dir)?;
        // A rename keeps a crash from leaving a half-written index for the next boot to read.
        let path = self.path();
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, body)?;
        std::fs::rename(&temporary, &path)
    }
}

/// Parses `name uuid`, case-folding the name. Anything else is `None`; the caller logs it.
fn parse_line(line: &str) -> Option<(String, PlayerId)> {
    let mut fields = line.split_whitespace();
    let name = fields.next()?;
    let raw_id = fields.next()?;
    if fields.next().is_some() {
        return None;
    }
    let id = PlayerId::parse_str(raw_id).ok()?;
    Some((name.to_ascii_lowercase(), id))
}

#[cfg(test)]
mod tests {
    use sunrise_plugin_sdk::events::player::PlayerJoinEvent;
    use sunrise_plugin_sdk::lifecycle::{LogLevel, RecordingLogger};

    use super::*;
    use crate::game::native_guest_turn_tests::with_guests;
    use crate::game::plugin_host::SunrisePluginHost;

    fn index_path(dir: &Path) -> PathBuf {
        dir.join(INDEX_FILE)
    }

    fn join(game: &mut crate::game::ServerGame<'_>, id: u128) {
        let mut event = PlayerJoinEvent {
            player: PlayerId::new(id),
            join_message: None,
        };
        game.plugin_player_join(&mut event).expect("the join hook");
    }

    /// Requirement 1 and 4: writes are case-folded and a name keeps one line, newest UUID.
    #[test]
    fn the_index_keeps_one_lowercase_line_per_name_and_overwrites_the_uuid() {
        let data = tempfile::tempdir().expect("a plugin data folder");
        let logger = RecordingLogger::new();
        let mut index = PlayerIndex::load(data.path(), &logger);

        index.record("Alice", PlayerId::new(7), &logger);
        assert_eq!(
            std::fs::read_to_string(index_path(data.path())).expect("the first write"),
            format!("alice {}\n", PlayerId::new(7)),
        );

        index.record("ALICE", PlayerId::new(9), &logger);
        assert_eq!(
            std::fs::read_to_string(index_path(data.path())).expect("the overwrite"),
            format!("alice {}\n", PlayerId::new(9)),
            "one lowercase line holding the newest UUID",
        );

        index.record("bob", PlayerId::new(11), &logger);
        let reloaded = PlayerIndex::load(data.path(), &logger);
        let entries: Vec<_> = reloaded.entries().collect();
        assert_eq!(
            entries,
            vec![("alice", PlayerId::new(9)), ("bob", PlayerId::new(11))],
            "a reload reads the same two unique names",
        );
        assert!(
            reloaded.players.get("nobody").is_none(),
            "an unknown name has no entry",
        );
    }

    /// Requirements 1 and 2 end to end: a join writes, a restart resolves, any case works,
    /// and an unknown name is `None`.
    #[test]
    fn a_join_writes_the_index_and_a_restart_resolves_the_name_case_insensitively() {
        with_guests(|game| {
            let data = tempfile::tempdir().expect("a plugin data folder");
            game.plugin_host_mut().set_data_dir(data.path());
            game.plugin_boot().expect("the first plugin boot");

            join(game, 12);
            assert_eq!(
                std::fs::read_to_string(index_path(data.path())).expect("the written index"),
                format!("guest12 {}\n", PlayerId::new(12)),
                "the join wrote one lowercase line",
            );

            // The same player joining again keeps one line.
            join(game, 12);
            assert_eq!(
                std::fs::read_to_string(index_path(data.path()))
                    .expect("the rewritten index")
                    .lines()
                    .count(),
                1,
                "a repeat join does not grow the index",
            );

            // Server restart on the same data dir: a fresh host loads the index into its
            // offline player map.
            game.plugin_shutdown().expect("the plugin teardown");
            *game.plugin_host_mut() = SunrisePluginHost::new_empty();
            game.plugin_host_mut().set_data_dir(data.path());
            game.plugin_boot().expect("the second plugin boot");

            for looked_up in ["guest12", "GUEST12", "Guest12"] {
                let player = game
                    .plugin_host()
                    .live_host()
                    .server()
                    .offline_player_by_name(looked_up)
                    .unwrap_or_else(|| panic!("{looked_up} resolves after the restart"));
                assert_eq!(player.id(), PlayerId::new(12), "{looked_up}");
                assert_eq!(
                    player.name(),
                    Some("guest12"),
                    "{looked_up} reads the lowercase name",
                );
            }
            assert!(
                game.plugin_host()
                    .live_host()
                    .server()
                    .offline_player_by_name("nobody")
                    .is_none(),
                "an unknown name resolves to None",
            );
        });
    }

    /// Requirement 3: unparsable lines are logged and skipped, and the good line after them
    /// still loads through the host logger at boot.
    #[test]
    fn a_corrupt_index_line_is_ignored_and_logged_at_boot() {
        with_guests(|game| {
            let data = tempfile::tempdir().expect("a plugin data folder");
            let alice = PlayerId::new(0x1234);
            std::fs::write(
                index_path(data.path()),
                format!(
                    "no-uuid\n\
                     bob not-a-uuid\n\
                     \n\
                     carol {alice} trailing-token\n\
                     alice {alice}\n"
                ),
            )
            .expect("the seeded index");

            game.plugin_host_mut().set_data_dir(data.path());
            game.plugin_boot()
                .expect("the corrupt lines never abort the boot");

            let server = game.plugin_host().live_host().server();
            let loaded = server
                .offline_player_by_name("ALICE")
                .expect("the good line after the corrupt ones loaded");
            assert_eq!(loaded.id(), alice);
            assert!(
                server.offline_player_by_name("bob").is_none(),
                "an unparsable UUID is not indexed",
            );
            assert!(
                server.offline_player_by_name("carol").is_none(),
                "an extra field is not indexed",
            );
            let warnings = server
                .logger()
                .entries()
                .into_iter()
                .filter(|entry| entry.level == LogLevel::Warn)
                .count();
            assert_eq!(warnings, 4, "each malformed line was logged once");
        });
    }

    /// Requirement 5: an unwritable data dir logs and continues; the join still succeeds.
    #[test]
    fn a_join_survives_an_unwritable_data_dir() {
        with_guests(|game| {
            let data = tempfile::tempdir().expect("a plugin data folder");
            // A regular file where the data dir should be: reads and writes both fail.
            let blocked = data.path().join("blocked");
            std::fs::write(&blocked, b"not a folder").expect("the blocker file");
            game.plugin_host_mut().set_data_dir(&blocked);
            game.plugin_boot()
                .expect("the unreadable index never aborts the boot");

            join(game, 13);

            let warnings = game
                .plugin_host()
                .live_host()
                .server()
                .logger()
                .entries()
                .into_iter()
                .filter(|entry| entry.level == LogLevel::Warn)
                .count();
            // Boot and join each attempt a read, and the write fails too; the requirement is
            // that every failure is logged and none is fatal, not that the count is exactly two.
            assert!(
                warnings >= 2,
                "the failed reads and the failed write were each logged, got {warnings}",
            );
            assert!(
                !blocked.join(INDEX_FILE).exists(),
                "no index file was created",
            );
        });
    }
}
