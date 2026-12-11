//! The tail of a mob's death: the wither rose, the copper golem's preserved
//! equipment, and the notice `living_death_post` hears once it has all run.
use super::*;
use sunrise_gameplay_common::game::native_namespaced_id::namespaced;

impl crate::game::ServerGame<'_> {
    /// `LivingEntity.die` after `dropAllDeathLoot`: the wither rose, the
    /// equipment `dropEquipment` owes the copper golem, and then the
    /// `broadcastEntityEvent` moment (`ServerLivingEntityEvents.AFTER_DEATH`).
    /// `source` is the blow `living_death` heard; a death it cancelled never
    /// reaches here.
    pub(in crate::game) fn finish_mob_death(
        &mut self,
        m: &Mob,
        dying: &mut Mob,
        source: Option<(&'static str, u32)>,
        credited_player: Option<u128>,
    ) {
        self.create_wither_rose(m);
        if m.species() == Species::CopperGolem {
            // CopperGolem.dropEquipment: the preserved equipment too.
            self.golem_drop_equipment(dying);
        }
        if self
            .plugin_host
            .event_listeners::<sunrise_plugin_sdk::events::entity::EntityDeathEvent>()
        {
            let kind = namespaced(&m.kind.id);
            let entity_type = kind
                .split_once(':')
                .and_then(|(namespace, key)| {
                    sunrise_plugin_sdk::pdc::NamespacedKey::new(namespace, key).ok()
                })
                .or_else(|| sunrise_plugin_sdk::pdc::NamespacedKey::new("minecraft", kind).ok());
            if let Some(entity_type) = entity_type {
                let mut event = sunrise_plugin_sdk::events::entity::EntityDeathEvent {
                    entity_id: sunrise_plugin_sdk::entity::EntityId::new(u64::from(m.core.id)),
                    entity_type,
                    drops: Vec::new(),
                    dropped_exp: 0,
                    cancelled: false,
                };
                self.plugin_dispatch(&mut event);
            }
        }
        if !mod_api::__private::listened(mod_api::HookId::LivingDeathPost) {
            return;
        }
        let (damage_type, attacker) = source.unwrap_or(("minecraft:generic", 0));
        let kind = namespaced(&m.kind.id);
        self.native_living_death_post(mod_api::__private::LivingDeathPostCall {
            entity: m.core.id,
            kind: &kind,
            damage_type,
            attacker,
            player: None,
            credited_player,
            message_key: None,
        });
    }
}
