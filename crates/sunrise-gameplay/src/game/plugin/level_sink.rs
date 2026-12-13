//! The plugin side of the level sink: one handle to the shared bus and this level's world.
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use sunrise_plugin_sdk::event::EventBus;
use sunrise_plugin_sdk::identity::{PlayerId, WorldId};
use sunrise_plugin_sdk::level::TestLevelServer;

use crate::game::ServerGame;

/// The plugin side of the level sink; the event adapters live in `plugin_level_sink_levels`.
pub struct PluginLevelSink {
    pub(super) bus: EventBus,
    pub(super) world: WorldId,
    /// The world-scoped state behind `LevelContext::with_server`: the SDK's reference
    /// provider, bound to this sink's world so a handler cannot reach another level.
    pub(super) server: TestLevelServer,
    /// The roster last published to `server`, so a steady tick costs one map lookup per guest.
    seeded: Mutex<BTreeMap<u128, String>>,
}

impl PluginLevelSink {
    pub fn new(bus: EventBus, world: WorldId) -> Self {
        let server = TestLevelServer::new(world.clone());
        Self {
            bus,
            world,
            server,
            seeded: Mutex::new(BTreeMap::new()),
        }
    }

    /// The world-scoped server state a handler borrows through `with_server`.
    ///
    /// The host keeps the world's online players here; the sink never invents one.
    pub fn server(&self) -> &TestLevelServer {
        &self.server
    }

    /// The current level changed: bind the sink to `world` and forget the old roster.
    ///
    /// One sink serves the level in place, so a dimension switch must move it with the game;
    /// the SDK state is rebuilt for the new world rather than carried across.
    pub(in crate::game) fn rebind(&mut self, world: WorldId) {
        if self.world == world {
            return;
        }
        self.world = world.clone();
        self.server = TestLevelServer::new(world);
        self.seeded
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// The engine boundary: publish the server's online guests as this level's roster.
    ///
    /// [`ServerGame::with_level_access`] calls this on every entry, so a level handler's
    /// `with_server` sees the players online when the event fires. The steady state allocates
    /// nothing: a guest whose id and name are already seeded is skipped, and only a join,
    /// rename or leave touches the SDK's world state.
    pub(in crate::game) fn sync_players(&self, game: &ServerGame<'_>) {
        let hub = game.server.lan.as_ref().map(|host| &host.hub);
        let mut seeded = self.seeded.lock().unwrap_or_else(PoisonError::into_inner);
        let mut online = 0;
        let mut changed = false;
        if let Some(hub) = hub {
            for guest in hub
                .online_players()
                .filter(|guest| guest.dimension == self.world.as_str())
            {
                online += 1;
                if seeded.get(&guest.uuid) != Some(&guest.name) {
                    changed = true;
                    break;
                }
            }
        }
        if !changed && seeded.len() == online {
            return;
        }
        let mut next = BTreeMap::new();
        if let Some(hub) = hub {
            for guest in hub
                .online_players()
                .filter(|guest| guest.dimension == self.world.as_str())
            {
                next.insert(guest.uuid, guest.name.clone());
            }
        }
        self.server.with_state(|state| {
            for (uuid, name) in &next {
                if seeded.get(uuid) != Some(name) {
                    state.add_player(PlayerId::new(*uuid), name.clone());
                }
            }
            for (uuid, name) in seeded.iter() {
                if !next.contains_key(uuid) {
                    state.add_offline_player(PlayerId::new(*uuid), name.clone());
                }
            }
        });
        *seeded = next;
    }
}
