//! The plugin side of the level sink: one handle to the shared bus and this level's world.
use sunrise_plugin_sdk::event::EventBus;
use sunrise_plugin_sdk::identity::WorldId;

/// The plugin side of the level sink; the event adapters live in `plugin_level_sink_levels`.
pub struct PluginLevelSink {
    pub(super) bus: EventBus,
    pub(super) world: WorldId,
}

impl PluginLevelSink {
    pub fn new(bus: EventBus, world: WorldId) -> Self {
        Self { bus, world }
    }
}
