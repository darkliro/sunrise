//! The plugin side of the level sink: one handle to the shared bus and this level's world.
use sunrise_plugin_sdk::event::EventBus;
use sunrise_plugin_sdk::identity::WorldId;
use sunrise_plugin_sdk::level::TestLevelServer;

/// The plugin side of the level sink; the event adapters live in `plugin_level_sink_levels`.
pub struct PluginLevelSink {
    pub(super) bus: EventBus,
    pub(super) world: WorldId,
    /// The world-scoped state behind `LevelContext::with_server`: the SDK's reference
    /// provider, bound to this sink's world so a handler cannot reach another level.
    pub(super) server: TestLevelServer,
}

impl PluginLevelSink {
    pub fn new(bus: EventBus, world: WorldId) -> Self {
        let server = TestLevelServer::new(world.clone());
        Self { bus, world, server }
    }

    /// The world-scoped server state a handler borrows through `with_server`.
    ///
    /// The host keeps the world's online players here; the sink never invents one.
    pub fn server(&self) -> &TestLevelServer {
        &self.server
    }
}
