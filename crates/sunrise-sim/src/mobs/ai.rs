//! The per-tick mob update in vanilla order (`Entity.baseTick`,
//! `LivingEntity.baseTick/tick/aiStep`, `Mob.serverAiStep`) and the
//! dispatch to each species family's goals and special behaviour.
pub use freezing::{can_freeze, gaze_disguised, wears_gaze_disguise};
mod feeding;
mod flower_contact;
mod freezing;
use flower_contact::flower_contact_effects;
use std::ops::ControlFlow;

pub use feeding::takes_food;

use super::{
    Damage, DamageKind, Mob, MobEffectAction, MobEvent, MobWorld, ModEffectTicks, Species,
    TargetChange, Who, ai_pause, aquatic, armor, axolotl,
    control::{BodyRotation, LookControl, MoveControl},
    entity_sounds, farm, finalize,
    goals::{Cx, GoalSelector},
    hostile, hurt_by, leash,
    nav::Navigation,
    path::{PATH_TYPES, Path},
    push::root_vehicle,
    riders, undead, variants, villager_brain,
};
use super::{
    NamedDamage, allay, animal_brain, armadillo, bat, bee, breeze, camel, caravan, control,
    copper_golem, creaking, cube, enderman, equine, fox, frog, goals, goat, golem, guardian,
    happy_ghast, illager, illusioner, living, llama, monster_brain, nautilus, nav, nether,
    neutral_anger, panda, parrot, path, phantom, piglin, polar_bear, rabbit, raider, ravager,
    shulker, sniffer, spear_use, strider, sulfur_cube, sync, tame, trader, turtle, vex, villager,
    warden, warden_brain, witch, wither, world, zombie_villager,
};

use crate::blocks::Fluid;
use crate::breathing::{AirStep, Breath};
use crate::health::DamageLevel;
use sunrise_core::{
    geometry::{Aabb, Axis, ShapeOp, Vec3, VoxelShape},
    random::RandomSource,
};
use sunrise_world::native_load_context::{LoopContext, LoopSide};

#[cfg(test)]
#[path = "effect_modifier_tests.rs"]
pub(crate) mod effect_modifier_tests;
#[cfg(test)]
#[path = "fall_flying_tests.rs"]
mod fall_flying_tests;
#[path = "ai_glide.rs"]
mod glide;
#[cfg(test)]
mod inside_walk_tests;
use glide::update_fall_flying;
#[cfg(test)]
#[path = "cramming_tests.rs"]
mod cramming_tests;
#[cfg(test)]
#[path = "wet_fire_tests.rs"]
mod wet_fire_tests;

mod block_walk;
mod effects;
mod environment;
mod family;
mod inside;
mod movement;
mod server;
mod state;
mod step;
mod step_motion;
mod swing;
mod tick_state;
pub(crate) use self::block_walk::*;
pub use self::effects::*;
pub(crate) use self::environment::{
    BaseTick, InsideTemperature, in_powder_snow, in_rain, play_ambient,
};
pub use self::environment::{ambient_sound, tick_swing};
use self::environment::{base_tick, continue_base_tick, finish_air, freeze_tick, honey_slide};
#[cfg(test)]
pub(crate) use self::environment::{in_wall, turtle_ambient_silent};
pub use self::family::{
    Family, brain_target, custom_move_control, family, is_monster, register, set_brain_target,
    writes_brain_target,
};
use self::family::{drop_invalid_player_target, pre_tick};
pub(crate) use self::inside::*;
pub(crate) use self::movement::*;
pub use self::server::*;
pub use self::state::{
    Ai, AirPause, BrainStage, BreedingResume, DamageResume, DrinkResume, InsidePause, InsideResume,
    MobMovement, Pause, TickProgress,
};
use self::state::{
    AiPause, AiStage, AirDamage, BaseStage, BreedingPhase, DamageTail, MovementPhase, PushPhase,
    SelectorPhase, goal_pause_to_ai, pause_movement,
};
pub(crate) use self::step_motion::*;
pub(crate) use self::tick_state::*;
pub(super) use step::inherited_step_sound;

use crate::powder_snow::particle_velocity as powder_snow_particle_velocity;

impl AirPause {
    /// Whether the mob is still the live one the air was decided for, with the
    /// air and maximum the decision read. Otherwise the update is refused.
    pub fn still_valid(&self, m: &Mob) -> bool {
        m.core.id == self.mob
            && m.core.join == self.join
            && !m.removed
            && m.alive()
            && m.air == self.step.air
            && m.max_air_supply() == self.step.max
    }
}

#[cfg(test)]
mod powder_snow_particle_tests;

// Keep the actual selectors (including partially updated goal state) attached to
// their mob even when a goal callback unwinds. Drop does not invoke goal code.
struct BorrowedGoalSelectors<'a> {
    mob: &'a mut Mob,
    targets: GoalSelector,
    goals: GoalSelector,
}

impl<'a> BorrowedGoalSelectors<'a> {
    fn new(mob: &'a mut Mob) -> Self {
        Self {
            targets: std::mem::take(&mut mob.ai.targets),
            goals: std::mem::take(&mut mob.ai.goals),
            mob,
        }
    }
}

impl Drop for BorrowedGoalSelectors<'_> {
    fn drop(&mut self) {
        self.mob.ai.targets = std::mem::take(&mut self.targets);
        self.mob.ai.goals = std::mem::take(&mut self.goals);
    }
}

#[cfg(test)]
mod selector_restore_tests;

// LivingEntity.aiStep travelRidden: a player rider still drives a NoAI mount.
fn ridden_without_ai(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    pause_movement: bool,
) -> ControlFlow<AiPause> {
    if !m.alive() || !super::equine::controlled(m) {
        return ControlFlow::Continue(());
    }
    super::equine::ridden_step(m, w.loop_context);
    m.handle_jumping(w);
    let input = Vec3::new(
        f64::from(m.ai.xxa),
        f64::from(m.ai.yya),
        f64::from(m.ai.zza),
    );
    if super::equine::moved_by_client(m) {
        m.core.velocity = Vec3::ZERO;
    } else {
        m.travel_until_pause(w, level, input, events, pause_movement)
            .map_break(|travel| AiPause::Movement(MovementPhase::Travel(travel)))?;
        hurt_teleports(m, w, events);
    }
    ControlFlow::Continue(())
}

/// The replacement slot the staging pass writes at the head of `server_ai_step`, for tests: a
/// plain build has no slot (`#[replaceable]` does nothing there), so a test installs its copy
/// of the function here, on its own thread, and the head check above calls it as the staged
/// head check calls an installed native row's copy.
#[cfg(test)]
mod server_ai_slot;

#[cfg(test)]
mod server_ai_brain_tests;

/// Mob.checkDespawn, before the tick (players are the only despawn
/// reference). Returns false when the mob is discarded.
fn check_despawn(m: &mut Mob, w: &MobWorld) -> bool {
    // A mannequin is a LivingEntity, which never despawns.
    if m.species() == Species::Mannequin {
        return true;
    }
    // `MobDespawnEvent` comes first in NeoForge's `Mob.checkDespawn`, so an answer
    // other than `Default` skips vanilla's checks and their `nextInt(800)` draw.
    match std::mem::take(&mut m.despawn) {
        mod_api::Despawn::Allow => return false,
        mod_api::Despawn::Deny => return true,
        _ => {}
    }
    // Mob.checkDespawn discards disallowed types even when persistent or NoAI.
    if w.difficulty.effective == 0.0 && !m.kind.allowed_in_peaceful() {
        return false;
    }
    let Some(p) = w.nearest_player else {
        return true;
    };
    let d = m.distance_sqr(p);
    let persistent = m.persistent || requires_custom_persistence(m);
    // removeWhenFarAway: animals, villagers, golems, patrols and raiders,
    // zombie villagers being cured and ridden mobs stay, bar the two felines.
    let feline_goes = feline_removed_when_far(m.species(), m.extra.tame || m.extra.trusting, m.age);
    let removable = !(never_removed_when_far(m.species())
        || super::aquatic::named_keeps_it(m)
        || m.kind.category == "creature" && m.kind.flags.animal && !m.extra.jockey && !feline_goes
        || super::raider::keeps_alive(m, d)
        || super::zombie_villager::keeps_alive(m)
        || super::riders::keeps_alive(m));
    // MobCategory.getDespawnDistance / getNoDespawnDistance
    let despawn = if m.kind.category == "water_ambient" {
        64.0
    } else {
        128.0
    };
    if !persistent && d > despawn * despawn && removable {
        return false;
    }
    if !persistent
        && m.ai.no_action_time > 600
        && m.random.next_int_bound(800).unwrap_or(1) == 0
        && d > 32.0 * 32.0
        && removable
    {
        return false;
    }
    if d < 32.0 * 32.0 {
        m.ai.no_action_time = 0;
    }
    true
}
/// `Cat.removeWhenFarAway` and `Ocelot.removeWhenFarAway`: an untamed cat or an
/// untrusting ocelot is removed once it is older than 2400 ticks. That is
/// `Entity.tickCount`, not `AgeableMob.age`, which only counts a baby up to
/// adulthood. `Animal.removeWhenFarAway` keeps every other animal.
fn feline_removed_when_far(s: Species, tamed: bool, ticks: u32) -> bool {
    matches!(s, Species::Cat | Species::Ocelot) && !tamed && ticks > 2400
}
/// The types whose `removeWhenFarAway` is always false (`Villager`,
/// `WanderingTrader`, `AbstractGolem`: iron, snow and copper golems and
/// shulkers; `Allay`, `Warden`), and the wither, whose `checkDespawn` never
/// removes it for distance.
fn never_removed_when_far(s: Species) -> bool {
    matches!(
        s,
        Species::Villager
            | Species::WanderingTrader
            | Species::IronGolem
            | Species::SnowGolem
            | Species::CopperGolem
            | Species::Shulker
            | Species::Allay
            | Species::Warden
            | Species::Wither
    )
}
/// Mob.doHurtTarget: attack damage (+ species extras) to the target.
pub use super::combat::do_hurt_target;

#[cfg(test)]
mod bucket_axolotl_tests;
#[cfg(test)]
mod despawn_tests {
    use super::*;
    /// Village villagers are placed without PersistenceRequired (unlike the
    /// village's iron golem), so they must never despawn for distance.
    #[test]
    fn villagers_traders_and_golems_never_despawn_for_distance() {
        for s in [
            Species::Villager,
            Species::WanderingTrader,
            Species::IronGolem,
            Species::SnowGolem,
            Species::CopperGolem,
            Species::Shulker,
        ] {
            assert!(never_removed_when_far(s), "{s:?}");
        }
        for s in [Species::Zombie, Species::ZombieVillager, Species::Pillager] {
            assert!(!never_removed_when_far(s), "{s:?}");
        }
    }

    /// `Cat.removeWhenFarAway` (`!isTame() && tickCount > 2400`) and
    /// `Ocelot.removeWhenFarAway` (`!isTrusting() && tickCount > 2400`): the two
    /// animals vanilla lets go, on `Entity.tickCount` and never on
    /// `AgeableMob.age`, which an adult keeps at 0.
    #[test]
    fn an_untamed_feline_goes_once_it_is_old() {
        for s in [Species::Cat, Species::Ocelot] {
            assert!(!feline_removed_when_far(s, false, 2400), "{s:?}");
            assert!(feline_removed_when_far(s, false, 2401), "{s:?}");
            assert!(!feline_removed_when_far(s, true, 12000), "{s:?}");
        }
        // Animal.removeWhenFarAway: every other animal stays at any age.
        for s in [Species::Cow, Species::Sheep, Species::Wolf] {
            assert!(!feline_removed_when_far(s, false, 12000), "{s:?}");
        }
    }
    /// `AbstractFish.removeWhenFarAway` and `Axolotl.removeWhenFarAway`: a fish or
    /// an axolotl with a custom name is kept however far it swims, while the name
    /// saves no other mob — a monster still goes.
    #[test]
    #[ignore = "daily"]
    fn a_named_fish_or_axolotl_never_despawns() {
        crate::mobs::world::with_test_world(&[], |w, types| {
            let far = MobWorld {
                side: crate::motion::dry_side(),
                variant_tables: None,
                // 200 blocks from the player: past the 128 a monster loses.
                nearest_player: Some(Vec3::new(200.0, 64.0, 0.0)),
                ..w.clone()
            };
            let checked = |id: &str, name: Option<&str>| {
                let kind = std::sync::Arc::new(types.types[id].clone());
                let mut m = Mob::new(1, kind, Vec3::new(0.0, 64.0, 0.0), 0.0);
                m.custom_name = name.map(str::to_owned);
                despawn_check(&mut m, &far)
            };
            for fish in ["minecraft:cod", "minecraft:salmon", "minecraft:axolotl"] {
                assert!(checked(fish, Some("Bubbles")), "{fish} keeps its name");
                assert!(!checked(fish, None), "{fish} without one goes");
            }
            // A name is not persistence for anything else.
            assert!(!checked("minecraft:zombie", Some("Bubbles")));
        });
    }
}

#[cfg(test)]
mod frog_tests;

#[cfg(test)]
mod poison_effect_tests;

#[cfg(test)]
mod hit_effect_tests;

#[cfg(test)]
mod attack_sound_tests;

#[cfg(test)]
mod same_vehicle_push_tests;

#[cfg(test)]
mod warden_push_tests;

#[cfg(test)]
mod ridden_tests;

#[cfg(test)]
mod bed_wake_tests;

#[cfg(test)]
mod turtle_ambient_tests;

#[cfg(test)]
mod feed_tests;

#[cfg(test)]
mod forgiveness_tests;

#[cfg(test)]
mod endermite_goal_tests;

#[cfg(test)]
mod villager_ambient_tests;

#[cfg(test)]
mod fox_screech_tests;

#[cfg(test)]
mod age_up_tests;

#[cfg(test)]
mod in_wall_tests;

#[cfg(test)]
mod burn_and_rose_tests;

#[cfg(test)]
mod wither_block_slowdown_tests;

#[cfg(test)]
mod silverfish_walk_target_tests;

#[cfg(test)]
mod iron_golem_push_tests;

#[cfg(test)]
mod allay_healing_tests;

#[cfg(test)]
mod noai_ridden_tests;

#[cfg(test)]
mod noai_species_step_tests;

#[cfg(test)]
mod ravager_noai_tests;

#[cfg(test)]
mod air_tests;

#[cfg(test)]
mod flight_effect_fall_tests;

#[cfg(test)]
mod breathing_effect_tests;

#[cfg(test)]
mod dolphin_noai_air_tests;

#[cfg(test)]
mod oxygen_bonus_tests;

#[cfg(test)]
mod noai_breather_air_tests;

#[cfg(test)]
mod freeze_tests;
#[cfg(test)]
mod happy_ghast_ambient_tests;

#[cfg(test)]
mod hidden_speed_causal_tests;

#[cfg(test)]
mod trader_llama_no_ai_tests;

#[cfg(test)]
#[path = "aistep_order_tests.rs"]
mod aistep_order_tests;
#[cfg(test)]
#[path = "hurt_teleport_contact_tests.rs"]
mod hurt_teleport_contact_tests;

#[cfg(test)]
mod hidden_absorption_promotion_tests;

#[cfg(test)]
mod baby_speed_tests;
#[cfg(test)]
mod walk_target_tests;
