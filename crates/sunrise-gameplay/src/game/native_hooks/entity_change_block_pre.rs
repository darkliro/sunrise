/// The hook points. Each does nothing in Sunrise.
impl crate::game::ServerGame<'_> {
    /// A mob or a player is about to change the block at `pos`: a landing's
    /// trampling (farmland to dirt, a turtle egg breaking), before its
    /// neighbour updates and events. `player` is the player whose landing it
    /// was, `entity` and `kind` the mob for a mob's landing (`None` and the
    /// player's type here). `from` and `to` are engine states; dispatch lifts both to owned API values. Set `cancel`
    /// and the block stays as it was and nothing the change would have caused
    /// happens, as Bukkit's `EntityChangeBlockEvent` (@API:entity_change_block_pre@).
    pub(in crate::game) fn native_entity_change_block_pre(
        &mut self,
        call: super::fire::EntityChangeBlockPreCall<'_>,
    ) {
        // The plugin event is the same decision the mod hook makes: the block stays
        // when either vetoes it.
        if self
            .plugin_host
            .event_listeners::<sunrise_plugin_sdk::events::entity::EntityChangeBlockEvent>()
        {
            let id = call.entity.map(u64::from).or_else(|| {
                let own = self.own_entity_id();
                (own > 0).then_some(u64::from(own as u32))
            });
            let mut event = sunrise_plugin_sdk::events::entity::EntityChangeBlockEvent {
                entity_id: sunrise_plugin_sdk::entity::EntityId::new(id.unwrap_or_default()),
                world: self.plugin_world_id(),
                pos: sunrise_plugin_sdk::spatial::BlockPos::new(
                    call.pos[0],
                    call.pos[1],
                    call.pos[2],
                ),
                to: self.plugin_block_state(call.to),
                cancelled: false,
            };
            self.plugin_dispatch(&mut event);
            if event.cancelled {
                *call.cancel = true;
            }
        }
        self.fire_entity_change_block_pre(call);
    }
}

use sunrise_gameplay_common::game::player_identity::PlayerIdentityGameExt1 as _;
