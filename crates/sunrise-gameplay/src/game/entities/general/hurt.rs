//! PURPOSE: damage to a general entity row (#5084): `Entity.hurtServer` for a type a mod declares.
//! WHY: every damage route ends in one answer per kind, the one a Java class gives in its own
//! `hurtServer` override. The engine runs vanilla's guards, then the type's hurt part, and the part's
//! `accepted` is the hit's result.
//! REFS: vanilla `Entity.isInvulnerableToBase` (removed; `Invulnerable` unless the source
//! `#bypasses_invulnerability` or is a creative player's; `#is_fire` against fire immunity; `#is_fall`
//! against `#fall_damage_immune`), `Entity.isInvulnerableTo` (the guard, then NeoForge's
//! `EntityInvulnerabilityCheckEvent`), `Entity.hurtServer`, `Entity.markHurt`, `Entity.gameEvent`.
//! LOGS: none. READS-BY: `hurt_target` (`EntityRef::hurt`, `/damage`), a player's attack, projectile
//! hits, explosions, and a burning row's fire tick. ENDS-WHEN: never.

use crate::game::ServerGame;
use mod_api::EntityRef;
use sunrise_gameplay_common::game::{
    general::general_type_catalog, transactions::TransactionsGameExt as _,
};
use sunrise_items::items::EntityTypeTags;
use sunrise_sim::health::{BodyImmunity, HurtSource};

impl ServerGame<'_> {
    /// `Entity.hurtServer` for a general row: the engine's guards, then its type's part.
    pub(in crate::game) fn hurt_general_row_by(
        &mut self,
        id: u32,
        amount: f32,
        source: HurtSource<'_>,
        creative: bool,
    ) -> bool {
        if !amount.is_finite() || amount < 0.0 {
            return false;
        }
        let Some(damage) = self.common.health_resources.damage.id(source.damage_type) else {
            return false;
        };
        let Some(row) = self.common.general_row(id) else {
            return false;
        };
        let catalog = general_type_catalog();
        let kind = catalog.key(row.type_slot);
        let vanilla = BodyImmunity {
            removed: false, // general_row already excludes removed rows.
            invulnerable: row.base.invulnerable,
            creative_source: creative,
            fire_immune: catalog.fire_immune(row.type_slot),
            fall_immune: world_items!(self)
                .entity_type_tags
                .has_flag(kind, EntityTypeTags::FALL_DAMAGE_IMMUNE),
            source_has_tag: |tag| {
                self.common
                    .health_resources
                    .damage
                    .immunity_tag(damage, tag)
            },
        }
        .vanilla();
        if self.native_nonliving_invulnerable(id, kind, source, vanilla) {
            return false;
        }
        // The hit is announced before the general row takes it; a veto refuses it.
        let damage_source = sunrise_plugin_sdk::combat::DamageSource::new(
            sunrise_plugin_sdk::pdc::NamespacedKey::parse(source.damage_type).unwrap_or_else(
                |_| sunrise_plugin_sdk::pdc::NamespacedKey::minecraft_static("generic"),
            ),
            (source.causing != 0).then(|| {
                sunrise_plugin_sdk::entity::EntityId::new(u64::from(source.causing as u32))
            }),
            (source.direct != 0).then(|| {
                sunrise_plugin_sdk::entity::EntityId::new(u64::from(source.direct as u32))
            }),
            source.position.map(|[x, y, z]| {
                sunrise_plugin_sdk::spatial::Location::new(
                    self.plugin_world_id(),
                    x,
                    y,
                    z,
                    0.0,
                    0.0,
                )
            }),
        );
        if let Ok(damage_source) = damage_source {
            let cause = sdk_damage_cause(source.damage_type);
            if source.causing != 0 {
                let mut event = sunrise_plugin_sdk::events::entity::EntityDamageByEntityEvent {
                    entity_id: sunrise_plugin_sdk::entity::EntityId::new(u64::from(id)),
                    damager_id: sunrise_plugin_sdk::entity::EntityId::new(u64::from(
                        source.causing as u32,
                    )),
                    damage: f64::from(amount),
                    final_damage: f64::from(amount),
                    cause,
                    source: damage_source,
                    cancelled: false,
                };
                if self.plugin_dispatch(&mut event) && event.cancelled {
                    return false;
                }
            } else if let Some([x, y, z]) = source.position {
                let mut event = sunrise_plugin_sdk::events::entity::EntityDamageByBlockEvent {
                    entity_id: sunrise_plugin_sdk::entity::EntityId::new(u64::from(id)),
                    damager_block: Some(sunrise_plugin_sdk::spatial::BlockPos::new(
                        x.floor() as i32,
                        y.floor() as i32,
                        z.floor() as i32,
                    )),
                    damage: f64::from(amount),
                    final_damage: f64::from(amount),
                    cause,
                    source: damage_source,
                    cancelled: false,
                };
                if self.plugin_dispatch(&mut event) && event.cancelled {
                    return false;
                }
            }
        }
        if !mod_api::__private::entity_part_hooked(
            mod_api::HookId::GeneralEntityHurt,
            "general_entity_hurt",
            kind,
        ) {
            return false;
        }
        let Some(epoch) = self.common.native_lifecycle.epoch() else {
            return false;
        };
        let failures = mod_api::runtime::isolated_failures();
        let Ok(answer) = self.storage_transaction_settled(|game, _| {
            let answer =
                game.hurt_general_row_scoped(kind, EntityRef::new(epoch, id), &source, amount);
            if mod_api::runtime::isolated_failures() == failures {
                Ok(answer)
            } else {
                Err(())
            }
        }) else {
            return false;
        };
        if let Some(row) = self.common.general_row(id) {
            let at = [
                row.core.position.x,
                row.core.position.y,
                row.core.position.z,
            ];
            if answer.mark_hurt {
                self.common.persist.sync_velocity_entities.insert(id);
            }
            if answer.damage_event {
                self.sculk_prepare();
                let context = self.entity_event_context(id, None);
                self.post_game_event("minecraft:entity_damage", at, context);
            }
        }
        answer.accepted
    }
}

/// The SDK cause that matches a vanilla damage type id.
fn sdk_damage_cause(damage_type: &str) -> sunrise_plugin_sdk::combat::DamageCause {
    use sunrise_plugin_sdk::combat::DamageCause;
    match damage_type {
        "minecraft:player_attack" | "minecraft:mob_attack" | "minecraft:mob_attack_no_aggro" => {
            DamageCause::EntityAttack
        }
        "minecraft:player_sweep" => DamageCause::EntitySweepAttack,
        "minecraft:arrow"
        | "minecraft:trident"
        | "minecraft:thrown"
        | "minecraft:fireball"
        | "minecraft:wither_skull"
        | "minecraft:wind_charge"
        | "minecraft:spit"
        | "minecraft:llama_spit"
        | "minecraft:fireworks" => DamageCause::Projectile,
        "minecraft:explosion" | "minecraft:player_explosion" | "minecraft:bad_respawn_point" => {
            DamageCause::EntityExplosion
        }
        "minecraft:fall" | "minecraft:stalagmite" => DamageCause::Fall,
        "minecraft:on_fire" => DamageCause::FireTick,
        "minecraft:in_fire" => DamageCause::Fire,
        "minecraft:lava" | "minecraft:hot_floor" => DamageCause::Lava,
        "minecraft:drown" => DamageCause::Drowning,
        "minecraft:freeze" => DamageCause::Freeze,
        "minecraft:cactus" | "minecraft:sweet_berry_bush" | "minecraft:campfire" => {
            DamageCause::Contact
        }
        "minecraft:thorns" => DamageCause::Thorns,
        "minecraft:lightning_bolt" => DamageCause::Lightning,
        "minecraft:in_wall" => DamageCause::Suffocation,
        "minecraft:cramming" => DamageCause::Cramming,
        "minecraft:wither" => DamageCause::Wither,
        "minecraft:dragon_breath" => DamageCause::DragonBreath,
        "minecraft:magic" | "minecraft:indirect_magic" => DamageCause::Magic,
        "minecraft:starve" => DamageCause::Starvation,
        "minecraft:sonic_boom" => DamageCause::SonicBoom,
        "minecraft:mace_smash" => DamageCause::MaceSmash,
        "minecraft:generic_kill" => DamageCause::Kill,
        "minecraft:out_of_world" | "minecraft:outside_border" => DamageCause::Void,
        "minecraft:falling_block" | "minecraft:falling_anvil" => DamageCause::FallingBlock,
        "minecraft:fly_into_wall" => DamageCause::FlyIntoWall,
        "minecraft:dry_out" => DamageCause::Dryout,
        "minecraft:falling_stalactite" => DamageCause::Fall,
        "minecraft:sulfur_cube_hot" => DamageCause::HotFloor,
        _ => DamageCause::Custom,
    }
}
