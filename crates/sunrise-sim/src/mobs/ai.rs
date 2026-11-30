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
use glide::update_fall_flying;
#[cfg(test)]
#[path = "cramming_tests.rs"]
mod cramming_tests;
#[cfg(test)]
#[path = "wet_fire_tests.rs"]
mod wet_fire_tests;

mod block_walk;
mod borrowed;
pub(crate) use self::borrowed::*;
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
pub use self::tick_state::*;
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

// Keep the actual selectors (including partially updated goal state) attached to
// their mob even when a goal callback unwinds. Drop does not invoke goal code.

// LivingEntity.aiStep travelRidden: a player rider still drives a NoAI mount.

/// The replacement slot the staging pass writes at the head of `server_ai_step`, for tests: a
/// plain build has no slot (`#[replaceable]` does nothing there), so a test installs its copy
/// of the function here, on its own thread, and the head check above calls it as the staged
/// head check calls an installed native row's copy.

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
#[path = "aistep_order_tests.rs"]
mod aistep_order_tests;
#[cfg(test)]
#[path = "hurt_teleport_contact_tests.rs"]
mod hurt_teleport_contact_tests;

#[cfg(test)]
mod age_up_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    #[ignore = "daily"]
    fn sleep_answer_is_applied_with_or_without_ai() {
        let ran = crate::mobs::world::with_test_world(&[], |w, types| {
            for no_ai in [false, true] {
                for may_continue in [false, true] {
                    let kind = Arc::new(types.types["minecraft:villager"].clone());
                    let mut m = Mob::new(1, kind, Vec3::new(4.0, 220.0, 4.0), 0.0);
                    m.no_ai = no_ai;
                    m.no_gravity = true;
                    m.persistent = true;
                    m.extra.ints[1] = 1;
                    let ext = super::super::villager::ext_mut(&mut m);
                    ext.sleeping_pos = Some([4, 220, 4]);
                    ext.may_continue_sleeping = Some(may_continue);
                    tick(
                        &mut m,
                        w,
                        &mut crate::health::TestLevel::new(0).level(),
                        &mut Vec::new(),
                    );
                    assert_eq!(
                        super::super::villager::sleeping(&m),
                        may_continue,
                        "NoAI={no_ai}"
                    );
                }
            }
        });
        if !ran {
            eprintln!("sleep regression needs prepared vanilla resources");
        }
    }

    /// Official Java 26.3: NoAI leaves both age clocks running. AgeLocked
    /// holds a baby's age, but a positive breeding cooldown still expires.
    /// An undead horse's `canAgeUp` is false, so its foal's age never moves.
    #[test]
    #[ignore = "daily"]
    fn age_clocks_tick_with_no_ai_and_respect_baby_age_lock() {
        let ran = crate::mobs::world::with_test_world(&[], |w, types| {
            for species in [
                "pig",
                "cow",
                "horse",
                "turtle",
                "skeleton_horse",
                "zombie_horse",
            ] {
                for no_ai in [true, false] {
                    for locked in [false, true] {
                        for age in [-2, 2] {
                            let kind =
                                Arc::new(types.types[&format!("minecraft:{species}")].clone());
                            let mut m = Mob::new(1, kind, Vec3::new(4.0, 220.0, 4.0), 0.0);
                            m.no_ai = no_ai;
                            m.no_gravity = true;
                            m.persistent = true;
                            m.extra.age_locked = locked;
                            super::super::finalize::set_age(&mut m, age, None);
                            let (mut test_level, mut events) =
                                (crate::health::TestLevel::new(0), Vec::new());
                            let level = &mut test_level.level();
                            let expected = if age > 0 {
                                [1, 0, 0, 0]
                            } else if locked || matches!(species, "skeleton_horse" | "zombie_horse")
                            {
                                [-2, -2, -2, -2]
                            } else {
                                [-1, 0, 0, 0]
                            };
                            for (elapsed, expected_age) in expected.into_iter().enumerate() {
                                let previous_age = m.extra.age;
                                let previous_position = m.core.position;
                                tick(&mut m, w, level, &mut events);
                                assert_eq!(
                                    m.extra.age,
                                    expected_age,
                                    "{species}: NoAI={no_ai}, AgeLocked={locked}, initial Age={age}, tick={}",
                                    elapsed + 1
                                );
                                if no_ai {
                                    assert_eq!(m.core.velocity, Vec3::ZERO);
                                    // Growing dimensions can reposition the mob at adulthood.
                                    if previous_age != -1 || expected_age != 0 {
                                        assert_eq!(m.core.position, previous_position);
                                    }
                                }
                            }
                            if species == "turtle" && age < 0 && !locked {
                                assert_eq!(
                                    events
                                        .iter()
                                        .filter(|event| matches!(
                                            event,
                                            MobEvent::GiftLoot {
                                                table: "minecraft:gameplay/turtle_grow",
                                                ..
                                            }
                                        ))
                                        .count(),
                                    1,
                                    "growing up drops one scute"
                                );
                            }
                        }
                    }
                }
            }
        });
        if !ran {
            eprintln!("age clock regression needs prepared vanilla resources");
        }
    }

    /// A baby goat `age` ticks from adulthood, from no vanilla data.
    fn baby_goat(age: i32) -> Mob {
        let mut kind = crate::mobs::sensor_scan_tests::kind();
        let k = Arc::make_mut(&mut kind);
        k.id = "minecraft:goat".into();
        k.species = Species::Goat;
        let mut m = Mob::new(1, kind, Vec3::ZERO, 0.0);
        // setAge(-24000) as finalizeSpawn does, whose own crossing is where
        // `Goat.ageBoundaryReached` gives the newborn its 1.0.
        super::super::finalize::set_age(&mut m, age, None);
        m
    }

    /// `AgeableMob.ageUp` ends in `setAge`, and `setAge` is where
    /// `Goat.ageBoundaryReached` sets the attack damage to 2.0 for an adult:
    /// feeding a baby goat its last two meals makes it a 2.0 goat, and the
    /// meal that leaves it one tick short keeps the baby's 1.0.
    #[test]
    fn feeding_a_baby_goat_past_its_boundary_sets_the_adult_attack_damage() {
        let mut m = baby_goat(-21);
        assert_eq!(m.attrs.attack_damage, 1.0, "a newborn goat hits for 1");

        // 20 ticks of growth: age -1, still a baby.
        age_up(&mut m, 1, true);
        assert!(m.is_baby());
        assert_eq!(m.attrs.attack_damage, 1.0);

        // The next 20 ticks cross the boundary.
        age_up(&mut m, 1, true);
        assert!(!m.is_baby());
        assert_eq!(m.attrs.attack_damage, 2.0);
    }

    /// The same crossing on the tick path: `AgeableMob.aiStep` also ages the
    /// mob through `setAge`, so a goat on its last baby tick grows up with the
    /// adult damage rather than keeping the baby's.
    #[test]
    #[ignore = "daily"]
    fn a_goat_that_grows_up_on_its_tick_gets_the_adult_attack_damage() {
        let mut out: Option<(bool, f32)> = None;
        crate::mobs::world::with_test_world(&[], |w, types| {
            let kind = Arc::new(types.types["minecraft:goat"].clone());
            let mut m = Mob::new(1, kind, Vec3::ZERO, 0.0);
            // As a natural spawn leaves it, then on its last baby tick.
            super::super::finalize::goat_spawn(
                &mut m,
                &mut sunrise_core::random::LegacyRandom::new(0),
            );
            super::super::finalize::set_age(&mut m, -1, None);
            let (mut test_level, mut events) = (crate::health::TestLevel::new(0), Vec::new());
            let level = &mut test_level.level();
            tick(&mut m, w, level, &mut events);
            out = Some((m.is_baby(), m.attrs.attack_damage));
        });
        let Some((baby, damage)) = out else {
            return;
        };
        assert!(!baby, "the tick that reaches 0 grows it up");
        assert_eq!(damage, 2.0);
    }
}
#[cfg(test)]
mod air_tests {
    use super::*;

    /// A mob of `kind` in a pool, its eyes under, after `ticks` base ticks.
    fn air_after(kind: &str, air: i32, ticks: u32) -> Option<i32> {
        let build = |world: &mut crate::world::World,
                     registry: &sunrise_world::registry::BlockRegistry| {
            world.chunks.insert(
                (0, 0),
                std::sync::Arc::new(crate::chunk::Chunk::empty(0, 0)),
            );
            let water = registry.default_state("minecraft:water").unwrap();
            for x in 0..=4 {
                for z in 0..=4 {
                    for y in 0..=8 {
                        world.set(x, y, z, water).unwrap();
                    }
                }
            }
        };
        let mut out = None;
        crate::mobs::world::with_built_test_world(&[], build, |w, types| {
            let kind = std::sync::Arc::new(types.types[kind].clone());
            let mut m = Mob::new(1, kind, Vec3::new(2.5, 3.0, 2.5), 0.0);
            m.air = air;
            let mut events = Vec::new();
            let mut test_level = crate::health::TestLevel::new(0);
            for _ in 0..ticks {
                base_tick(&mut m, w, &mut test_level.level(), &mut events);
            }
            out = Some(m.air);
        });
        out
    }

    /// `LivingEntity.canBreatheUnderWater` on the drown path: the
    /// `can_breathe_under_water` tag (a guardian and a copper golem are in it, an
    /// iron golem is not), with the baby happy ghast and the sulfur cube holding a
    /// block on top of it and the golem's own `decreaseAirSupply` holding its air.
    /// 300 ticks take the air from 300 to 0 and 20 more deal the drown's 2.
    #[test]
    #[ignore = "daily"]
    fn the_types_the_jar_lists_breathe_under_water() {
        let build = |world: &mut crate::world::World,
                     registry: &sunrise_world::registry::BlockRegistry| {
            world.chunks.insert(
                (0, 0),
                std::sync::Arc::new(crate::chunk::Chunk::empty(0, 0)),
            );
            let water = registry.default_state("minecraft:water").unwrap();
            for x in 0..=4 {
                for z in 0..=4 {
                    for y in 0..=8 {
                        world.set(x, y, z, water).unwrap();
                    }
                }
            }
        };
        let ran = crate::mobs::world::with_built_test_world(&[], build, |w, types| {
            let drowned = |w: &MobWorld, id: &str, baby: bool, body: Option<&str>| {
                let kind = std::sync::Arc::new(types.types[id].clone());
                let mut m = Mob::new(1, kind, Vec3::new(2.5, 3.0, 2.5), 0.0);
                if baby {
                    m.extra.age = -24000;
                }
                m.extra.set_body(body.map(Into::into));
                let start = m.health;
                let mut events = Vec::new();
                let mut test_level = crate::health::TestLevel::new(0);
                for _ in 0..320 {
                    base_tick(&mut m, w, &mut test_level.level(), &mut events);
                }
                (start - m.health, m.air)
            };
            assert_eq!(drowned(w, "minecraft:guardian", false, None), (0.0, 300));
            assert_eq!(
                drowned(w, "minecraft:copper_golem", false, None),
                (0.0, 300)
            );
            // Not in the tag, and still no drowning damage: its decreaseAirSupply
            // is the identity, so its air stays at 300 and it never refills.
            assert_eq!(drowned(w, "minecraft:iron_golem", false, None), (0.0, 300));
            assert_eq!(drowned(w, "minecraft:happy_ghast", false, None), (2.0, 0));
            assert_eq!(drowned(w, "minecraft:happy_ghast", true, None), (0.0, 300));
            assert_eq!(drowned(w, "minecraft:sulfur_cube", false, None), (2.0, 0));
            assert_eq!(
                drowned(w, "minecraft:sulfur_cube", false, Some("minecraft:stone")),
                (0.0, 300)
            );

            // A replacement swaps which types breathe, without rebuilding their types.
            let mut items = w.items.unwrap().clone();
            items.set_entity_type_tags(crate::items::EntityTypeTags::from_ordered(
                [(
                    "minecraft:can_breathe_under_water".into(),
                    vec!["minecraft:cow".into()],
                )]
                .into(),
                items.entity_type_tags.ids().clone(),
            ));
            let w = MobWorld {
                items: Some(&items),
                ..w.clone()
            };
            assert_eq!(drowned(&w, "minecraft:guardian", false, None), (2.0, 0));
            assert_eq!(drowned(&w, "minecraft:cow", false, None), (0.0, 300));
        });
        // Without the extracted vanilla data the world cannot be built.
        assert!(ran, "vanilla data is missing");
    }

    /// `Dolphin.handleAirSupply` is empty and the dolphin isn't in
    /// `#can_breathe_under_water`: under water it loses a breath a tick from
    /// its 4800, as `LivingEntity.baseTick` takes it, so it must surface.
    #[test]
    #[ignore = "daily"]
    fn a_dolphin_holds_its_breath_under_water() {
        let Some(air) = air_after("minecraft:dolphin", 4800, 10) else {
            return;
        };
        assert_eq!(air, 4790);
    }

    /// `Dolphin.increaseAirSupply` hands back the whole 4800 maximum, so under Water
    /// Breathing a submerged dolphin is at 4800 on the next tick. An ordinary mob
    /// still climbs four at a time to 300, and a fish's own handler fills it to
    /// 300 in water. Air above the maximum is left alone.
    #[test]
    #[ignore = "daily"]
    fn a_dolphin_refills_to_its_own_maximum() {
        let build = |world: &mut crate::world::World,
                     registry: &sunrise_world::registry::BlockRegistry| {
            world.chunks.insert(
                (0, 0),
                std::sync::Arc::new(crate::chunk::Chunk::empty(0, 0)),
            );
            let water = registry.default_state("minecraft:water").unwrap();
            for x in 0..=4 {
                for z in 0..=4 {
                    for y in 0..=8 {
                        world.set(x, y, z, water).unwrap();
                    }
                }
            }
        };
        let ran = crate::mobs::world::with_built_test_world(&[], build, |w, types| {
            let after = |id: &str, start: i32, breathing: bool| {
                let kind = std::sync::Arc::new(types.types[id].clone());
                let mut m = Mob::new(1, kind, Vec3::new(2.5, 3.0, 2.5), 0.0);
                if breathing {
                    m.add_effect("minecraft:water_breathing", 100, 0);
                }
                m.air = start;
                let mut events = Vec::new();
                let mut test_level = crate::health::TestLevel::new(0);
                base_tick(&mut m, w, &mut test_level.level(), &mut events);
                (m.air, m.health)
            };
            assert_eq!(after("minecraft:dolphin", 100, true), (4800, 10.0));
            assert_eq!(after("minecraft:dolphin", 4800, false).0, 4799);
            assert_eq!(after("minecraft:dolphin", 5000, true).0, 5000);
            assert_eq!(after("minecraft:zombie", 100, true).0, 104);
            assert_eq!(after("minecraft:zombie", 299, true).0, 300);
            assert_eq!(after("minecraft:cod", 100, false).0, 300);
        });
        assert!(ran, "vanilla data is missing");
    }

    /// `WaterAnimal.handleAirSupply` asks `shouldTakeDrowningDamage`, which is
    /// `getAirSupply() <= -20`: a cod out of water with `{Air:-25}` still drowns, is
    /// reset to 0 and takes the 2.
    #[test]
    #[ignore = "daily"]
    fn a_water_creature_below_minus_twenty_still_drowns() {
        let ran = crate::mobs::world::with_test_world(&[], |w, types| {
            let drowned = |start: i32| {
                let kind = std::sync::Arc::new(types.types["minecraft:cod"].clone());
                let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.0, 0.5), 0.0);
                m.air = start;
                let health = m.health;
                let mut events = Vec::new();
                let mut test_level = crate::health::TestLevel::new(0);
                base_tick(&mut m, w, &mut test_level.level(), &mut events);
                (health - m.health, m.air)
            };
            assert_eq!(drowned(-25), (2.0, 0));
            assert_eq!(drowned(-20), (2.0, 0));
        });
        assert!(ran, "vanilla data is missing");
    }

    /// A copper golem is in `#can_breathe_under_water`: its air stays full.
    #[test]
    #[ignore = "daily"]
    fn a_copper_golem_breathes_under_water() {
        let Some(air) = air_after("minecraft:copper_golem", 300, 10) else {
            return;
        };
        assert_eq!(air, 300);
    }
}
#[cfg(test)]
mod allay_healing_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    #[ignore = "daily"]
    fn allays_heal_on_tenth_ticks_without_enabling_noai_work() {
        let ran = crate::mobs::world::with_test_world(&[], |w, types| {
            for no_ai in [true, false] {
                for initial in [10.0_f32, 19.5, 20.0] {
                    let kind = Arc::new(types.types["minecraft:allay"].clone());
                    let mut mob = Mob::new(1, kind, Vec3::new(16.5, 101.0, 16.5), 0.0);
                    mob.no_ai = no_ai;
                    mob.no_gravity = true;
                    mob.persistent = true;
                    mob.health = initial;
                    mob.extra.ints[2] = 37;
                    mob.extra.allay.get_or_insert_with(Default::default);
                    super::super::allay::set_pickup_cooldown(&mut mob, Some(41));
                    mob.extra.egg_time = 30;
                    assert_eq!(mob.attrs.max_health, 20.0);
                    assert_eq!(mob.age, 0);
                    let mut test_level = crate::health::TestLevel::new(0);
                    let mut level = test_level.level();
                    let mut events = Vec::new();
                    for elapsed in 1..=20 {
                        assert!(tick(&mut mob, w, &mut level, &mut events));
                        assert_eq!(mob.age, elapsed);
                        assert_eq!(
                            mob.health,
                            (initial + (elapsed / 10) as f32).min(20.0),
                            "NoAI={no_ai}, initial={initial}, tick={elapsed}"
                        );
                        assert_eq!(mob.extra.egg_time, 30 - elapsed as i32);
                        let skipped = if no_ai { 0 } else { elapsed as i32 };
                        assert_eq!(mob.extra.ints[2], 37 - skipped);
                        assert_eq!(
                            super::super::allay::pickup_cooldown(&mob),
                            Some(41 - skipped)
                        );
                    }
                }
            }
        });
        if !ran {
            eprintln!("Prepared mob data unavailable; Allay tick coverage did not run");
        }
    }
}
#[cfg(test)]
mod attack_sound_tests {
    use super::*;
    use crate::mobs::world::with_test_world;
    use std::sync::Arc;

    /// The sounds `do_hurt_target` raises for `kind` on a blow that landed,
    /// with `silent` set on the attacker; `None` without the extracted data.
    fn attack_sounds(kind: &str, silent: bool) -> Option<Vec<(&'static str, f32, f32)>> {
        let mut heard = Vec::new();
        let ran = with_test_world(&[], |w, types| {
            let mut m = Mob::new(
                1,
                Arc::new(types.types[kind].clone()),
                Vec3::new(0.5, 64.0, 0.5),
                0.0,
            );
            m.silent = silent;
            let (mut test_level, mut events) = (crate::health::TestLevel::new(0), Vec::new());
            let mut cx = Cx {
                w,
                level: &mut test_level.level(),
                events: &mut events,
            };
            do_hurt_target(&mut m, Who::Mob(2), &mut cx);
            heard = events
                .iter()
                .filter_map(|e| match e {
                    MobEvent::Sound(s, _, volume, pitch) => Some((*s, *volume, *pitch)),
                    _ => None,
                })
                .collect();
        });
        if !ran {
            return None;
        }
        Some(heard)
    }

    /// `Mob.doHurtTarget` ends with `playAttackSound`, which `Dolphin`,
    /// `Axolotl` and `Panda` override with their own bite at volume 1 and
    /// pitch 1. Without the dolphin arm its bite is silent (no sound event at
    /// all); the axolotl and the panda sit next to it as the control.
    #[test]
    #[ignore = "daily"]
    fn a_dolphins_blow_plays_its_attack_sound() {
        let Some(dolphin) = attack_sounds("minecraft:dolphin", false) else {
            return;
        };
        assert_eq!(dolphin, vec![("entity.dolphin.attack", 1.0, 1.0)]);
        for (kind, sound) in [
            ("minecraft:axolotl", "entity.axolotl.attack"),
            ("minecraft:panda", "entity.panda.bite"),
        ] {
            assert_eq!(
                attack_sounds(kind, false),
                Some(vec![(sound, 1.0, 1.0)]),
                "{kind}"
            );
        }
        // Entity.playSound skips a silent entity, so neither attack sound plays.
        for kind in ["minecraft:dolphin", "minecraft:axolotl", "minecraft:panda"] {
            assert_eq!(attack_sounds(kind, true), Some(vec![]), "{kind}");
        }
    }
}
#[cfg(test)]
mod baby_speed_tests {
    use super::*;
    use crate::mobs::{finalize, sensor_scan_tests::kind};
    use std::sync::Arc;
    use sunrise_core::geometry::Vec3;

    fn baby(species: Species, id: &str, speed: f64) -> Mob {
        let mut k = kind();
        let km = Arc::make_mut(&mut k);
        km.id = id.into();
        km.species = species;
        km.speed = speed;
        km.attributes = Arc::new(std::collections::HashMap::from([(
            "minecraft:movement_speed".to_owned(),
            speed,
        )]));
        let mut m = Mob::new(1, k, Vec3::ZERO, 0.0);
        finalize::set_baby(&mut m, true);
        m
    }

    /// #11994: movement reads the transient `minecraft:baby` modifier itself:
    /// `Zombie.SPEED_MODIFIER_BABY` +0.5 and `Piglin.SPEED_MODIFIER_BABY` +0.2
    /// (`ADD_MULTIPLIED_BASE`), and none once `/attribute ... modifier remove`
    /// took it away, until the next `setBaby`.
    #[test]
    fn a_babys_speed_follows_its_baby_modifier() {
        let mut zombie = baby(Species::Zombie, "minecraft:zombie", 0.23);
        // 0.23 + 0.23 x 0.5.
        assert_eq!(zombie.movement_speed(), 0.345_000_000_000_000_03);
        zombie
            .extra
            .attributes
            .get_or_insert_default()
            .baby_speed_removed = true;
        assert_eq!(zombie.movement_speed(), 0.23, "removed with /attribute");
        finalize::set_baby(&mut zombie, true);
        assert_eq!(
            zombie.movement_speed(),
            0.345_000_000_000_000_03,
            "setBaby adds it back"
        );
        // The piglin's is 0.2F widened to a double, not the zombie's 0.5:
        // 0.35 + 0.35 x 0.20000000298023224.
        let piglin = baby(Species::Piglin, "minecraft:piglin", 0.35);
        assert_eq!(piglin.movement_speed(), 0.420_000_001_043_081_3);
        let mut adult = baby(Species::Zombie, "minecraft:zombie", 0.23);
        finalize::set_baby(&mut adult, false);
        assert_eq!(adult.movement_speed(), 0.23);
    }
}
#[cfg(test)]
mod bed_wake_tests {
    use super::*;
    use crate::mobs::world::with_test_world;

    #[test]
    #[ignore = "daily"]
    fn loaded_sleeping_position_refreshes_in_actual_mob_tick() {
        use sunrise_core::nbt::Tag;
        let build = |world: &mut crate::world::World,
                     registry: &sunrise_world::registry::BlockRegistry| {
            world.chunks.insert(
                (0, 0),
                std::sync::Arc::new(crate::chunk::Chunk::empty(0, 0)),
            );
            let stone = registry.default_state("minecraft:stone").unwrap();
            for x in 0..12 {
                for z in 0..12 {
                    world.set(x, 63, z, stone).unwrap();
                }
            }
            let mut bed = registry
                .state(registry.default_state("minecraft:red_bed").unwrap())
                .unwrap()
                .clone();
            bed.properties.insert("facing".into(), "north".into());
            bed.properties.insert("occupied".into(), "false".into());
            for (part, z) in [("head", 0), ("foot", 1)] {
                bed.properties.insert("part".into(), part.into());
                world.set(0, 64, z, registry.id(&bed).unwrap()).unwrap();
            }
        };
        let ran = crate::mobs::world::with_built_test_world(&[], build, |w, types| {
            assert_eq!(w.block_name(0, 64, 0), "minecraft:red_bed");
            assert_eq!(w.prop(0, 64, 0, "part"), Some("head"));
            assert_eq!(w.prop(0, 64, 0, "facing"), Some("north"));
            let types = [(
                "minecraft:villager".to_owned(),
                std::sync::Arc::new(types.types["minecraft:villager"].clone()),
            )]
            .into_iter()
            .collect();
            let input = sunrise_core::nbt::parse_snbt(r#"{id:"minecraft:villager",Pos:[0.5d,64.5625d,0.5d],Health:20f,NoAI:1b,NoGravity:1b,PersistenceRequired:1b,sleeping_pos:[I;0,64,0],Motion:[0d,0d,0d]}"#).unwrap().0;
            let mut loaded =
                crate::entity_nbt::mob_from_nbt(&input, &types, 233, Some(w.registry)).unwrap();
            assert_eq!(
                loaded.core.position,
                Vec3::new(0.5, 64.5625, 0.5),
                "loading alone must not perform the first-tick correction"
            );
            assert!(loaded.first_tick && loaded.no_ai && loaded.no_gravity);
            assert!(super::super::villager::sleeping(&loaded));
            assert_eq!(
                super::super::villager::sleeping_pos(&loaded),
                Some([0, 64, 0])
            );
            let mut awake_input = input.clone();
            let Tag::Compound(ref mut fields) = awake_input else {
                unreachable!()
            };
            fields.remove(&"sleeping_pos".into());
            fields.insert(
                "Pos".into(),
                Tag::List(
                    [5.5_f64, 64.0, 5.5]
                        .map(|v| Tag::Double(v.to_bits()))
                        .to_vec(),
                ),
            );
            let mut awake =
                crate::entity_nbt::mob_from_nbt(&awake_input, &types, 234, Some(w.registry))
                    .unwrap();
            let mut normal = awake.clone();
            normal.core.id = 235;
            let mut normal_events = Vec::new();
            assert!(super::super::villager::start_sleeping(
                &mut normal,
                [0, 64, 0],
                w,
                &mut normal_events
            ));
            assert_eq!(normal.core.position, Vec3::new(0.5, 64.6875, 0.5));
            assert!(normal_events.iter().any(|e| matches!(
                e,
                MobEvent::BedOccupied {
                    pos: [0, 64, 0],
                    occupied: true
                }
            )));
            let mut fixture = crate::health::TestLevel::new(0);
            let mut loaded_events = Vec::new();
            for n in 1..=2 {
                assert!(loaded.tick(w, &mut fixture.level(), &mut loaded_events));
                assert_eq!(loaded.age, n);
                assert!(!loaded.first_tick);
                assert_eq!(
                    loaded.core.position,
                    Vec3::new(0.5, 64.6875, 0.5),
                    "actual loaded sleeper at tick {n}"
                );
                assert_eq!(loaded.core.velocity, Vec3::ZERO);
                assert_eq!(loaded.health, 20.0);
                assert_eq!(
                    super::super::villager::sleeping_pos(&loaded),
                    Some([0, 64, 0])
                );
                assert!(awake.tick(w, &mut fixture.level(), &mut Vec::new()));
                assert_eq!(awake.core.position, Vec3::new(5.5, 64.0, 5.5));
                assert!(!super::super::villager::sleeping(&awake));
                assert!(normal.tick(w, &mut fixture.level(), &mut normal_events));
                assert_eq!(normal.core.position, Vec3::new(0.5, 64.6875, 0.5));
                assert_eq!(normal.core.velocity, Vec3::ZERO);
            }
            assert!(
                !loaded_events
                    .iter()
                    .any(|e| matches!(e, MobEvent::BedOccupied { .. })),
                "refresh must not re-run startSleeping side effects"
            );
        });
        assert!(ran, "prepared Mob/bed world must actually run");
    }

    /// `LivingEntity.tick` wakes a sleeper whose bed is gone before
    /// `aiStep` — `Mob.no_ai` skips the step, not the check (#7875).
    fn no_ai_sleeper() -> Option<Mob> {
        let mut out = None;
        with_test_world(&[], |w, types| {
            let kind = std::sync::Arc::new(types.types["minecraft:villager"].clone());
            let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.0, 0.5), 0.0);
            m.no_ai = true;
            let mut events = Vec::new();
            // The empty world is all air: the "bed" it lies in is gone.
            assert!(super::super::villager::start_sleeping(
                &mut m,
                [0, 64, 0],
                w,
                &mut events
            ));
            let mut test_level = crate::health::TestLevel::new(0);
            let level = &mut test_level.level();
            tick(&mut m, w, level, &mut events);
            out = Some(m);
        });
        out
    }

    #[test]
    #[ignore = "daily"]
    fn a_sleeper_without_ai_still_stands_when_its_bed_is_gone() {
        let Some(m) = no_ai_sleeper() else { return };
        assert!(
            !super::super::villager::sleeping(&m),
            "a missing bed wakes a no-AI sleeper"
        );
    }
}
#[cfg(test)]
mod breathing_effect_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    #[ignore = "daily"]
    fn breathing_effects_and_bubble_columns_preserve_mob_air() {
        let root = std::path::PathBuf::from(std::env::var_os("SUNRISE_TEST_RESOURCES").unwrap());
        let ran =
            crate::mobs::world::with_resource_test_world(
                &root,
                &[],
                true,
                true,
                |world, registry| {
                    world
                        .chunks
                        .insert((0, 0), Arc::new(crate::chunk::Chunk::empty(0, 0)));
                    for (x0, name) in [(6, "minecraft:water"), (10, "minecraft:bubble_column")] {
                        let state = registry.default_state(name).unwrap();
                        for x in x0..=x0 + 1 {
                            for z in 2..=3 {
                                for y in 63..=67 {
                                    world.set(x, y, z, state).unwrap();
                                }
                            }
                        }
                    }
                    // Mixed columns distinguish the eye-block query from feet position.
                    for (x0, bubble_at_eye) in [(6, true), (10, false)] {
                        for x in x0..=x0 + 1 {
                            for z in 6..=7 {
                                for y in 63..=67 {
                                    let bubble = (y >= 65) == bubble_at_eye;
                                    let name = if bubble {
                                        "minecraft:bubble_column"
                                    } else {
                                        "minecraft:water"
                                    };
                                    world
                                        .set(x, y, z, registry.default_state(name).unwrap())
                                        .unwrap();
                                }
                            }
                        }
                    }
                },
                |world, types| {
                    let kind = Arc::new(types.types["minecraft:cow"].clone());
                    assert!(!kind.flags.needs_water);
                    assert!(!world.entity_tag_bit(
                        &kind,
                        crate::items::EntityTypeTags::CAN_BREATHE_UNDER_WATER
                    ));
                    let mut rows = Vec::new();
                    let mut failures = Vec::new();
                    for (scene, x, z) in [
                        (0, 2.5, 2.5),
                        (1, 6.5, 2.5),
                        (2, 10.5, 2.5),
                        (3, 6.5, 6.5),
                        (4, 10.5, 6.5),
                    ] {
                        for mask in 0..8 {
                            for air in [301, 300, 10, 0, -19, -20, -21] {
                                let mut mob = Mob::new(1, kind.clone(), Vec3::new(x, 64.0, z), 0.0);
                                mob.air = air;
                                for (bit, effect) in [
                                    (1, "minecraft:water_breathing"),
                                    (2, "minecraft:conduit_power"),
                                    (4, "minecraft:breath_of_the_nautilus"),
                                ] {
                                    if mask & bit != 0 {
                                        mob.add_effect(effect, 100, 0);
                                    }
                                }
                                base_tick(
                                    &mut mob,
                                    world,
                                    &mut crate::health::TestLevel::new(0).level(),
                                    &mut Vec::new(),
                                );
                                assert_eq!(
                                    mob.fluids.eye_in_water,
                                    scene != 0,
                                    "invalid fixture immersion"
                                );
                                rows.push(format!(
                                    "{scene} {mask} {air} {} {:08x}",
                                    mob.air,
                                    mob.health.to_bits()
                                ));
                                // Selected independent goldens from the pinned Cow.baseTick
                                // oracle. The parity harness compares all 280 air/health rows.
                                let expected = match (scene, mask, air) {
                                    (1, 1, 10)
                                    | (1, 2, 10)
                                    | (1, 5, 10)
                                    | (2, 0, 10)
                                    | (2, 4, 10)
                                    | (0, 4, 10)
                                    | (3, 0, 10) => Some((14, 10.0)),
                                    (1, 4, 10) | (4, 4, 10) => Some((10, 10.0)),
                                    (4, 0, 10) => Some((9, 10.0)),
                                    (1, 0, -19) => Some((0, 8.0)),
                                    _ => None,
                                };
                                if let Some(expected) = expected
                                    && (mob.air, mob.health) != expected
                                {
                                    failures.push((scene, mask, air, mob.air, mob.health));
                                }
                            }
                        }
                    }
                    if let Some(path) = std::env::var_os("SUNRISE_MOB_BREATHING_OUTPUT") {
                        std::fs::write(path, rows.join("\n") + "\n").unwrap();
                    }
                    assert!(failures.is_empty(), "mob air/health differs: {failures:?}");
                },
            );
        assert!(
            ran,
            "prepared resources must run the production breathing fixture"
        );
    }
}
#[cfg(test)]
mod bucket_axolotl_tests {
    use super::*;
    #[test]
    fn bucket_axolotl_uses_aquatic_not_generic_land_ai() {
        assert_eq!(family(Species::Axolotl), Family::Aquatic);
    }
}
#[cfg(test)]
mod burn_and_rose_tests {
    use super::*;
    use std::sync::Arc;
    use sunrise_world::registry::BlockRegistry;

    fn build_with(block: &'static str) -> impl FnOnce(&mut crate::world::World, &BlockRegistry) {
        move |world, registry| {
            let stone = registry.default_state("minecraft:stone").unwrap();
            let state = registry.default_state(block).unwrap();
            for cx in -1..1 {
                for cz in -1..1 {
                    world
                        .chunks
                        .insert((cx, cz), Arc::new(crate::chunk::Chunk::empty(cx, cz)));
                }
            }
            for x in -4..4 {
                for z in -4..4 {
                    world.set(x, 63, z, stone).unwrap();
                }
            }
            world.set(0, 64, 0, state).unwrap();
        }
    }

    /// Vanilla 26.3 witness recorded by `tools/test_first_tick_lava_burn_parity.py`: a NoAI pig in lava or dry air on its first and later ticks.
    #[test]
    #[ignore = "run by tools/test_first_tick_lava_burn_parity.py"]
    fn a_mob_loaded_in_lava_burns_on_its_first_tick() {
        let path = std::env::var("SUNRISE_FIRST_TICK_LAVA_BURN_WITNESS").expect(
            "run through tools/test_first_tick_lava_burn_parity.py, which records the witness",
        );
        let witness = std::fs::read_to_string(&path).unwrap_or_else(|err| {
            panic!(
                "missing witness {path} ({err}); run through tools/test_first_tick_lava_burn_parity.py"
            )
        });
        struct Row {
            in_lava: bool,
            initial_fire: i32,
            initial_absorption_bits: u32,
            ticks: usize,
            hurt_time: i32,
            fire: i32,
            health_bits: u32,
            absorption_bits: u32,
        }
        let mut rows = Vec::new();
        for line in witness.lines() {
            if line.is_empty() || line.starts_with('#') || line.starts_with("in_lava\t") {
                continue;
            }
            let mut cols = line.split('\t');
            let in_lava = match cols.next().unwrap() {
                "0" => false,
                "1" => true,
                other => panic!("unexpected in_lava flag {other} in {line}"),
            };
            let initial_fire: i32 = cols.next().unwrap().parse().unwrap();
            let initial_absorption_bits: u32 =
                u32::from_str_radix(cols.next().unwrap(), 16).unwrap();
            let ticks: usize = cols.next().unwrap().parse().unwrap();
            let hurt_time: i32 = cols.next().unwrap().parse().unwrap();
            let fire: i32 = cols.next().unwrap().parse().unwrap();
            let health_bits: u32 = u32::from_str_radix(cols.next().unwrap(), 16).unwrap();
            let absorption_bits: u32 = u32::from_str_radix(cols.next().unwrap(), 16).unwrap();
            assert!(
                cols.next().is_none(),
                "unexpected trailing column in {line}"
            );
            rows.push(Row {
                in_lava,
                initial_fire,
                initial_absorption_bits,
                ticks,
                hurt_time,
                fire,
                health_bits,
                absorption_bits,
            });
        }
        assert!(!rows.is_empty(), "empty 26.3 witness");
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            build_with("minecraft:lava"),
            |w, types| {
                for row in &rows {
                    let kind = Arc::new(types.types["minecraft:pig"].clone());
                    let pos = if row.in_lava {
                        Vec3::new(0.5, 64.0, 0.5)
                    } else {
                        Vec3::new(2.5, 64.0, 2.5)
                    };
                    let mut m = Mob::new(1, kind, pos, 0.0);
                    register(&mut m);
                    m.no_ai = true;
                    m.persistent = true;
                    m.fire_ticks = row.initial_fire;
                    m.absorption = f32::from_bits(row.initial_absorption_bits);
                    assert!(m.first_tick);
                    let (mut lr, mut events) = (crate::health::TestLevel::new(0), Vec::new());
                    for _ in 0..row.ticks {
                        events.clear();
                        assert!(tick(&mut m, w, &mut lr.level(), &mut events));
                    }
                    assert_eq!(
                        m.hurt_time, row.hurt_time,
                        "lava:{} Fire:{} abs:{:08x} ticks:{}",
                        row.in_lava, row.initial_fire, row.initial_absorption_bits, row.ticks
                    );
                    assert_eq!(
                        m.fire_ticks, row.fire,
                        "lava:{} Fire:{} abs:{:08x} ticks:{}",
                        row.in_lava, row.initial_fire, row.initial_absorption_bits, row.ticks
                    );
                    assert_eq!(
                        m.health.to_bits(),
                        row.health_bits,
                        "lava:{} Fire:{} abs:{:08x} ticks:{}",
                        row.in_lava,
                        row.initial_fire,
                        row.initial_absorption_bits,
                        row.ticks
                    );
                    assert_eq!(
                        m.absorption.to_bits(),
                        row.absorption_bits,
                        "lava:{} Fire:{} abs:{:08x} ticks:{}",
                        row.in_lava,
                        row.initial_fire,
                        row.initial_absorption_bits,
                        row.ticks
                    );
                }
            },
        );
        assert!(ran, "vanilla data is missing");
    }

    /// `LavaCauldronBlock.entityInside`: a pig in a lava cauldron is set alight and takes lava's
    /// 4, as a cooking chicken farm needs; one standing on the rim is not inside (#455).
    #[test]
    #[ignore = "daily"]
    fn a_mob_in_a_lava_cauldron_burns() {
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            |world, registry| {
                build_with("minecraft:lava_cauldron")(world, registry);
                // A second cauldron with powder snow on top of it.
                let cauldron = registry.default_state("minecraft:lava_cauldron").unwrap();
                let snow = registry.default_state("minecraft:powder_snow").unwrap();
                world.set(-3, 64, -3, cauldron).unwrap();
                world.set(-3, 65, -3, snow).unwrap();
            },
            |w, types| {
                for (y, hurt) in [(64.25, true), (65.0, false)] {
                    let kind = Arc::new(types.types["minecraft:pig"].clone());
                    let mut m = Mob::new(1, kind, Vec3::new(0.5, y, 0.5), 0.0);
                    register(&mut m);
                    m.no_ai = true;
                    m.no_gravity = true;
                    let start = m.health;
                    let (mut lr, mut events) = (crate::health::TestLevel::new(0), Vec::new());
                    assert!(tick(&mut m, w, &mut lr.level(), &mut events));
                    let expected = if hurt { start - 4.0 } else { start };
                    assert_eq!(m.health, expected, "at y {y}");
                    assert_eq!(m.fire_ticks > 0, hurt, "at y {y}");
                }

                let kind = Arc::new(types.types["minecraft:pig"].clone());
                let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.96875, 0.5), 0.0);
                register(&mut m);
                crate::mobs::finalize::set_baby(&mut m, true);
                m.previous = m.core.position;
                let start = m.health;
                let (mut lr, mut events) = (crate::health::TestLevel::new(0), Vec::new());
                // A baby fits between the walls: above the fill but within
                // the block bounds is still outside the inside shape.
                effects_from_blocks(&mut m, w, &mut lr.level(), &mut events);
                assert_eq!(m.fire_ticks, 0);
                assert_eq!(m.health, start);

                // Neither box overlaps the cauldron at the ends of the move,
                // but the sweep crosses it and ignites, thaws and hurts once.
                m.previous = Vec3::new(-0.5, 64.5, 0.5);
                m.core.position = Vec3::new(1.5, 64.5, 0.5);
                m.ticks_frozen = 100;
                effects_from_blocks(&mut m, w, &mut lr.level(), &mut events);
                assert_eq!(m.fire_ticks, 300);
                assert_eq!(m.health, start - 4.0);
                assert_eq!(m.ticks_frozen, 0);

                // The hurt runs after the ignition: a pig the lava kills is
                // already burning when it dies.
                let kind = Arc::new(types.types["minecraft:pig"].clone());
                let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.25, 0.5), 0.0);
                register(&mut m);
                m.previous = m.core.position;
                m.health = 1.0;
                effects_from_blocks(&mut m, w, &mut lr.level(), &mut events);
                assert!(!m.alive());
                assert_eq!(m.fire_ticks, 300);

                // CLEAR_FREEZE thaws a fire-immune mob, which the lava neither
                // lights nor hurts.
                let kind = Arc::new(types.types["minecraft:blaze"].clone());
                let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.25, 0.5), 0.0);
                register(&mut m);
                m.previous = m.core.position;
                m.ticks_frozen = 100;
                let (start, fire) = (m.health, m.fire_ticks);
                effects_from_blocks(&mut m, w, &mut lr.level(), &mut events);
                assert_eq!((m.ticks_frozen, m.fire_ticks, m.health), (0, fire, start));

                // Feet in the lava and back in the powder snow above, in one
                // step: the ignition comes first, so the burning pig melts the
                // snow before EXTINGUISH puts it out.
                let kind = Arc::new(types.types["minecraft:pig"].clone());
                let mut m = Mob::new(1, kind, Vec3::new(-2.5, 64.25, -2.5), 0.0);
                register(&mut m);
                m.previous = m.core.position;
                let start = m.health;
                events.clear();
                effects_from_blocks(&mut m, w, &mut lr.level(), &mut events);
                assert_eq!(m.health, start - 4.0);
                assert!(!m.is_on_fire());
                assert!(events.iter().any(|event| matches!(
                    event,
                    MobEvent::BreakBlock {
                        pos: [-3, 65, -3],
                        ..
                    }
                )));
            },
        );
        assert!(ran, "vanilla data is missing");
    }

    fn golem(types: &crate::mobs::MobTypes) -> Mob {
        let kind = Arc::new(types.types["minecraft:iron_golem"].clone());
        let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.0, 0.5), 0.0);
        register(&mut m);
        m
    }

    fn zombie(types: &crate::mobs::MobTypes) -> Mob {
        let kind = Arc::new(types.types["minecraft:zombie"].clone());
        let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.0, 0.5), 0.0);
        register(&mut m);
        m.no_ai = true;
        m.random = sunrise_core::random::LegacyRandom::new(3);
        m
    }

    /// `Mob.isSunBurnTick`: `isInWaterOrRain() || isInPowderSnow || wasInPowderSnow`
    /// is not burnable, so a zombie standing in powder snow only freezes. The
    /// draws are the mob's own, so the answer over a run of them is fixed.
    #[test]
    #[ignore = "daily"]
    fn powder_snow_keeps_a_zombie_from_burning_in_daylight() {
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            build_with("minecraft:powder_snow"),
            |w, types| {
                let mut day = w.clone();
                day.monsters_burn = true;
                let mut m = zombie(types);
                let burns = |m: &mut Mob| (0..500).any(|_| sun_burn_tick(m, &day));
                assert!(!burns(&mut m), "in the powder snow at (0, 64, 0)");
                // The same mob out of it, in plain daylight: the same draws burn it.
                m.core.position = Vec3::new(3.5, 64.0, 3.5);
                assert!(!m.in_powder_snow);
                assert!(burns(&mut m), "in plain daylight");
                // Having been in the powder snow last tick (`wasInPowderSnow`).
                m.was_in_powder_snow = true;
                assert!(!burns(&mut m), "was in the powder snow");
                // It waits that one tick before the sun reaches it.
                m.was_in_powder_snow = false;
                assert!(burns(&mut m), "the tick after it stepped out");
            },
        );
        assert!(ran, "vanilla data is missing");
    }

    /// `PowderSnowBlock.entityInside`: a mob that is already burning destroys
    /// the powder snow (`mobGriefing`) and is put out, once, and then no longer
    /// catches fire there in daylight.
    #[test]
    #[ignore = "daily"]
    fn a_burning_zombie_in_powder_snow_breaks_the_block_and_is_put_out() {
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            build_with("minecraft:powder_snow"),
            |w, types| {
                let mut day = w.clone();
                day.monsters_burn = true;
                let mut m = zombie(types);
                m.ignite_for_ticks(100);
                assert!(m.is_on_fire());
                let (mut lr, mut events) = (crate::health::TestLevel::new(7), Vec::new());
                assert!(tick(&mut m, &day, &mut lr.level(), &mut events));
                let broken: Vec<([i32; 3], bool)> = events
                    .iter()
                    .filter_map(|e| match e {
                        MobEvent::BreakBlock { pos, drop, .. } => Some((*pos, *drop)),
                        _ => None,
                    })
                    .collect();
                assert_eq!(broken, vec![([0, 64, 0], false)], "the powder snow breaks");
                assert_eq!(m.fire_ticks, 0, "and puts the zombie out");
                events.clear();
                for _ in 0..200 {
                    tick(&mut m, &day, &mut lr.level(), &mut events);
                }
                assert!(!m.removed, "the zombie stays");
                assert_eq!(m.fire_ticks, 0, "no sun burn while it stands in it");
                assert!(
                    !events
                        .iter()
                        .any(|e| matches!(e, MobEvent::BreakBlock { .. })),
                    "nothing left to destroy"
                );
            },
        );
        assert!(ran, "vanilla data is missing");
    }

    /// `WitherRoseBlock.entityInside` tests the world difficulty and
    /// `isInvulnerableTo(wither)`, not the regional difficulty of a fresh
    /// chunk and not the hit timer: a golem that was just hurt still gets it.
    #[test]
    #[ignore = "daily"]
    fn wither_rose_applies_wither_whatever_the_hit_timer_and_local_difficulty() {
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            build_with("minecraft:wither_rose"),
            |w, types| {
                let mut m = golem(types);
                m.invulnerable = 15;
                assert_eq!(w.difficulty.base, 2);
                flower_contact_effects(&mut m, w);
                assert!(m.has_effect("minecraft:wither"), "normal difficulty");

                let mut peaceful = w.clone();
                peaceful.difficulty = crate::mobs::spawning::LocalDifficulty::new(0, 18000, 0, 0.0);
                let mut m = golem(types);
                flower_contact_effects(&mut m, &peaceful);
                assert!(!m.has_effect("minecraft:wither"), "peaceful");
            },
        );
        assert!(ran, "vanilla data is missing");
    }

    /// `Entity.checkInsideBlocks` runs `WitherRoseBlock.entityInside` for every
    /// block the box sweeps between the tick's start and end: a zombie falling
    /// three blocks in one tick (about terminal speed) passes through the
    /// rose's cell between the two boxes and gets wither, while one standing
    /// beside it does not.
    #[test]
    #[ignore = "daily"]
    fn a_mob_falling_past_a_wither_rose_gets_wither_and_one_beside_it_does_not() {
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            build_with("minecraft:wither_rose"),
            |w, types| {
                // Boxes 65..67 and 62..64: the rose's cell 64 is between them.
                let mut falling = zombie(types);
                falling.previous = Vec3::new(0.5, 65.0, 0.5);
                falling.core.position = Vec3::new(0.5, 62.0, 0.5);
                flower_contact_effects(&mut falling, w);
                assert!(
                    falling.has_effect("minecraft:wither"),
                    "inside the rose on the way past it"
                );

                let mut beside = zombie(types);
                beside.previous = Vec3::new(3.5, 64.0, 0.5);
                beside.core.position = Vec3::new(3.5, 64.0, 0.5);
                flower_contact_effects(&mut beside, w);
                assert!(!beside.has_effect("minecraft:wither"), "beside it");
            },
        );
        assert!(ran, "vanilla data is missing");
    }

    /// `applyEffectsFromBlocks` runs after `baseTick` counted the fire and
    /// the invulnerable time down: standing in lava a golem reads Fire 300
    /// (not 299) after its first tick, and the hit that tick starts has its
    /// full invulnerable time.
    #[test]
    #[ignore = "daily"]
    fn lava_ignites_to_the_full_time_and_hits_after_the_timers_count_down() {
        let mut test_level = crate::health::TestLevel::new(0);
        let level = &mut test_level.level();
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            build_with("minecraft:lava"),
            |w, types| {
                let mut m = golem(types);
                m.no_ai = true;
                m.no_gravity = true;
                let mut events = Vec::new();
                let start = m.health;
                assert!(tick(&mut m, w, level, &mut events));
                assert_eq!(m.health, start - 4.0, "one lava hit");
                assert_eq!(m.fire_ticks, 300, "fire after the first tick");
                assert_eq!(m.invulnerable, 20, "the hit's own invulnerable time");
                for _ in 0..10 {
                    assert!(tick(&mut m, w, level, &mut events));
                }
                assert_eq!(m.health, start - 8.0, "second hit on tick 11");
                assert_eq!(m.fire_ticks, 300);
            },
        );
        assert!(ran, "the vanilla test resources must be available");
    }
}
#[cfg(test)]
mod dolphin_noai_air_tests {
    use super::*;
    use std::sync::Arc;

    fn check(water: bool, no_ai: bool, initial: i32, expected: [i32; 2]) {
        let build = |world: &mut crate::world::World,
                     registry: &sunrise_world::registry::BlockRegistry| {
            world
                .chunks
                .insert((0, 0), Arc::new(crate::chunk::Chunk::empty(0, 0)));
            if water {
                let water = registry.default_state("minecraft:water").unwrap();
                for x in 0..=4 {
                    for z in 0..=4 {
                        for y in 0..=8 {
                            world.set(x, y, z, water).unwrap();
                        }
                    }
                }
            }
        };
        let ran = crate::mobs::world::with_built_test_world(&[], build, |w, types| {
            let kind = Arc::new(types.types["minecraft:dolphin"].clone());
            let mut mob = Mob::new(1, kind, Vec3::new(2.5, 3.0, 2.5), 0.0);
            mob.no_ai = no_ai;
            mob.no_gravity = true;
            mob.persistent = true;
            mob.attrs.speed = 0.0;
            mob.air = initial;
            let mut test_level = crate::health::TestLevel::new(0);
            let mut events = Vec::new();
            assert_eq!(mob.health, 10.0);
            assert_eq!(mob.max_air_supply(), 4800);
            for (index, expected) in expected.into_iter().enumerate() {
                assert!(tick(&mut mob, w, &mut test_level.level(), &mut events));
                assert_eq!(mob.age, (index + 1) as u32);
                assert_eq!(mob.fluids.eye_in_water, water);
                assert_eq!(mob.health, 10.0);
                assert_eq!(mob.no_ai, no_ai);
                assert_eq!(
                    mob.air,
                    expected,
                    "water={water}, NoAI={no_ai}, initial={initial}, tick={}",
                    index + 1
                );
            }
        });
        if !ran {
            eprintln!("Prepared mob data unavailable; Dolphin full-tick coverage did not run");
        }
    }

    /// `Dolphin.tick` restores max air after super.tick for a NoAI dolphin,
    /// even when that superclass tick refilled or consumed loaded air.
    #[test]
    #[ignore = "daily"]
    fn noai_dolphins_restore_air_after_the_full_mob_tick() {
        for water in [false, true] {
            for initial in [4800, 100] {
                check(water, true, initial, [4800, 4800]);
            }
        }
    }

    /// The NoAI exception must not suppress normal underwater consumption.
    #[test]
    #[ignore = "daily"]
    fn normal_dolphins_keep_their_underwater_countdown() {
        check(true, false, 4800, [4799, 4798]);
    }
}
#[cfg(test)]
mod endermite_goal_tests {
    use super::*;
    use crate::mobs::world::with_test_world;

    /// `Endermite.registerGoals` is the silverfish's family list without the
    /// stone tricks: a powder-snow climb, a stroll at 1.0 and a
    /// `HurtByTargetGoal` that alerts the others. The generic monster block
    /// an unlisted species gets has none of those (stroll 0.8, no alert).
    #[test]
    #[ignore = "daily"]
    fn an_endermite_takes_the_hostile_goal_list() {
        let ran = with_test_world(&[], |_, types| {
            let m = Mob::new(
                1,
                std::sync::Arc::new(types.types["minecraft:endermite"].clone()),
                Vec3::ZERO,
                0.0,
            );
            assert_eq!(family(m.species()), Family::Hostile);
            assert!(
                m.ai.goals.has("ClimbOnTopOfPowderSnow"),
                "ClimbOnTopOfPowderSnowGoal"
            );
            assert!(m.ai.goals.has("Stroll"), "WaterAvoidingRandomStrollGoal");
            assert!(m.ai.targets.has("HurtByTarget"));
            assert!(m.ai.targets.has("NearestTarget"));
        });
        assert!(ran, "vanilla data is missing");
    }
}
#[cfg(test)]
mod feed_tests {
    use super::*;
    use crate::mobs::MobTypes;
    use std::sync::Arc;

    /// `Animal.mobInteract` (#2780): food grows a tamed baby cat or wolf
    /// (`canAgeUp`), so `Wolf.mobInteract` and `Cat.mobInteract` see the click
    /// consumed and do not make it sit. Only an adult that cannot breed now,
    /// or an age-locked baby, leaves the food to the sit toggle.
    #[test]
    fn food_grows_a_tamed_baby_cat_or_wolf() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.local/sunrise-client")
            .join(sunrise_core::VANILLA_VERSION);
        if !root.join("entity-types.json").exists() {
            return;
        }
        let data = MobTypes::load(&root).unwrap();
        let mut level = crate::health::TestLevel::new(0);
        for id in ["minecraft:wolf", "minecraft:cat"] {
            let kind = Arc::new(data.types.get(id).unwrap().clone());
            let mut m = Mob::new(1, kind, Vec3::new(0.0, 4.0, 0.0), 0.0);
            m.extra.tame = true;
            m.extra.age = -24000;
            assert!(takes_food(&m), "{id}: a tamed baby takes its food");
            assert!(feed_animal(&mut m, level.random(), None).is_some(), "{id}");
            // getSpeedUpSecondsWhenFeeding(24000): a tenth of 1200 seconds.
            assert_eq!(m.extra.age, -24000 + 120 * 20, "{id}: grew a tenth");
            assert_eq!(m.extra.in_love, 0, "{id}: a baby does not fall in love");

            m.extra.age_locked = true;
            assert!(!takes_food(&m), "{id}: an age-locked baby cannot grow");
            m.extra.age_locked = false;

            m.extra.age = 0;
            assert!(takes_food(&m), "{id}: an adult can breed");
            m.extra.in_love = 600;
            assert!(!takes_food(&m), "{id}: already in love");
            m.extra.in_love = 0;
            m.extra.age = 6000;
            assert!(!takes_food(&m), "{id}: breeding cooldown");
        }
    }

    /// `Animal.mobInteract`'s growing branch is `canAgeUp()` — `isBaby() &&
    /// !isAgeLocked()` — and a species `canBeABaby` says is never a baby does
    /// not grow when fed, however negative its `Age` is: a frog spawned with
    /// `Age` at `getBabyStartAge` keeps its food. A cow at the same age takes
    /// it and grows a tenth.
    #[test]
    fn a_mob_that_cannot_be_a_baby_never_takes_the_food_that_grows_it() {
        let mob = |id: &str, species: Species, age: i32| {
            let mut kind = crate::mobs::sensor_scan_tests::kind();
            let k = Arc::make_mut(&mut kind);
            k.id = id.into();
            k.species = species;
            let mut m = Mob::new(1, kind, Vec3::ZERO, 0.0);
            m.extra.age = age;
            m
        };
        let mut level = crate::health::TestLevel::new(0);
        let mut frog = mob("minecraft:frog", Species::Frog, -24_000);
        assert!(!frog.is_baby());
        assert!(!takes_food(&frog), "a frog is never a baby");
        assert!(feed_animal(&mut frog, level.random(), None).is_none());
        assert_eq!(frog.extra.age, -24_000, "it does not grow");

        let mut cow = mob("minecraft:cow", Species::Cow, -24_000);
        assert!(cow.is_baby());
        assert!(takes_food(&cow));
        assert!(feed_animal(&mut cow, level.random(), None).is_some());
        assert_eq!(cow.extra.age, -24_000 + 120 * 20, "it grows a tenth");
    }

    /// `Turtle.canFallInLove` (#8612): a turtle that already carries an egg
    /// cannot fall in love, so `Animal.mobInteract` refuses its food — it is
    /// neither eaten nor turned into love mode.
    #[test]
    fn a_turtle_carrying_an_egg_refuses_its_food() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.local/sunrise-client")
            .join(sunrise_core::VANILLA_VERSION);
        if !root.join("entity-types.json").exists() {
            return;
        }
        let data = MobTypes::load(&root).unwrap();
        let mut level = crate::health::TestLevel::new(0);
        let kind = Arc::new(data.types.get("minecraft:turtle").unwrap().clone());
        let mut m = Mob::new(1, kind, Vec3::new(0.0, 4.0, 0.0), 0.0);
        m.extra.age = 0;

        m.extra.flag = true;
        assert!(crate::mobs::turtle::has_egg(&m));
        assert!(!takes_food(&m), "an egg-carrying turtle refuses its food");
        assert!(
            feed_animal(&mut m, level.random(), None).is_none(),
            "and does not enter love mode"
        );
        assert_eq!(m.extra.in_love, 0);

        m.extra.flag = false;
        assert!(takes_food(&m), "a turtle without an egg takes it");
        assert!(feed_animal(&mut m, level.random(), None).is_some());
        assert_eq!(m.extra.in_love, 600);
    }
}
#[cfg(test)]
mod flight_effect_fall_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    #[ignore = "daily"]
    fn flight_effects_reset_accumulated_fall_distance_even_without_ai() {
        let root = std::path::PathBuf::from(std::env::var_os("SUNRISE_TEST_RESOURCES").unwrap());
        let ran = crate::mobs::world::with_resource_test_world(
            &root,
            &[],
            true,
            true,
            |world, _| {
                world
                    .chunks
                    .insert((0, 0), Arc::new(crate::chunk::Chunk::empty(0, 0)));
            },
            |world, types| {
                let mut failures = Vec::new();
                let mut rows = Vec::new();
                for effect in [
                    None,
                    Some("minecraft:levitation"),
                    Some("minecraft:slow_falling"),
                ] {
                    for no_ai in [false, true] {
                        for velocity_y in [0.0, 0.2, -0.2] {
                            let kind = Arc::new(types.types["minecraft:cow"].clone());
                            let mut mob = Mob::new(1, kind, Vec3::new(2.5, 64.0, 2.5), 0.0);
                            mob.no_ai = no_ai;
                            mob.no_gravity = true;
                            mob.persistent = true;
                            mob.fall_distance = 12.0;
                            mob.core.velocity.y = velocity_y;
                            if let Some(effect) = effect {
                                mob.add_effect(effect, 100, 0);
                            }
                            let mut test_level = crate::health::TestLevel::new(0);
                            assert!(tick(
                                &mut mob,
                                world,
                                &mut test_level.level(),
                                &mut Vec::new()
                            ));
                            // The pinned Java aiStep resets before travel. A
                            // downward move then adds 0.2F of NEW fall distance;
                            // NoAI skips movement but must still erase the old fall.
                            let expected = match (effect.is_some(), no_ai, velocity_y < 0.0) {
                                (false, false, true) => 12.200000002980232,
                                (true, false, true) => 0.20000000298023224,
                                (false, _, _) => 12.0,
                                (true, _, _) => 0.0,
                            };
                            let name = effect.unwrap_or("none").trim_start_matches("minecraft:");
                            rows.push(format!(
                                "{name} {no_ai} {:016x} {:016x}",
                                velocity_y.to_bits(),
                                mob.fall_distance.to_bits()
                            ));
                            if mob.fall_distance != expected {
                                failures.push((effect, no_ai, velocity_y, mob.fall_distance));
                            }
                        }
                    }
                }
                if let Some(path) = std::env::var_os("SUNRISE_MOB_FALL_RESET_OUTPUT") {
                    std::fs::write(path, rows.join("\n") + "\n").unwrap();
                }
                assert!(failures.is_empty(), "fall distance differs: {failures:?}");
            },
        );
        assert!(ran, "prepared resources must run the integration fixture");
    }
}
#[cfg(test)]
mod forgiveness_tests {
    use super::*;
    use std::sync::Arc;

    fn mob(species: Species) -> Mob {
        let mut t = (*crate::mobs::sensor_scan_tests::kind()).clone();
        t.species = species;
        Mob::new(1, Arc::new(t), Vec3::ZERO, 0.0)
    }

    #[test]
    fn forgiveness_keeps_cancelled_target_but_ends_anger() {
        let mut golem = mob(Species::IronGolem);
        golem.extra.angry_at = Some(Who::Player);
        golem.extra.anger = 300;
        golem.ai.target = Some(Who::Player);
        assert!(forgives_dead_player(&golem));
        forgive_dead_player_with_change(&mut golem, super::super::TargetChange::Keep);
        assert_eq!(golem.ai.target, Some(Who::Player));
        assert_eq!(golem.extra.anger, 0);

        golem.extra.angry_at = Some(Who::Player);
        forgive_dead_player_with_change(
            &mut golem,
            super::super::TargetChange::Set(Some(Who::Mob(7))),
        );
        assert_eq!(golem.ai.target, Some(Who::Mob(7)));
    }

    #[test]
    #[ignore = "daily"]
    fn peaceful_drops_an_iron_golems_existing_player_target() {
        crate::mobs::world::with_test_world(&[], |world, _| {
            let mut world = world.clone();
            world.player = Some(crate::mobs::world::test_player(Vec3::new(1.0, 0.0, 0.0)));
            world.difficulty = super::super::spawning::LocalDifficulty::new(0, 18000, 0, 0.0);
            let mut golem = mob(Species::IronGolem);
            golem.ai.target = Some(Who::Player);
            golem.extra.anger = 300;
            golem.ai.last_hurt_by = Some(Who::Player);
            let mut events = Vec::new();
            tick(
                &mut golem,
                &world,
                &mut crate::health::TestLevel::new(0).level(),
                &mut events,
            );
            assert_eq!(golem.ai.target, None);
            assert_eq!(golem.extra.anger, 0);
            assert_eq!(golem.ai.last_hurt_by, None);
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, MobEvent::AttackPlayer(..)))
            );
        });
    }

    /// The enderman's and zombified piglin's persistent anger is the target
    /// they hold: a dying player they are angry at takes it (and the last
    /// hurt by) with them, as `NeutralMob.playerDied` does through
    /// `stopBeingAngry`.
    #[test]
    fn a_target_anger_at_the_dying_player_ends() {
        for species in [Species::Enderman, Species::ZombifiedPiglin] {
            let mut m = mob(species);
            m.ai.target = Some(Who::Player);
            m.ai.last_hurt_by = Some(Who::Player);
            forgive_dead_player(&mut m);
            assert_eq!(m.ai.target, None, "{species:?}");
            assert_eq!(m.ai.last_hurt_by, None, "{species:?}");
            // Anger at something else is not the dying player's to end.
            let mut m = mob(species);
            m.ai.target = Some(Who::Mob(7));
            forgive_dead_player(&mut m);
            assert_eq!(m.ai.target, Some(Who::Mob(7)), "{species:?}");
        }
    }

    /// The iron golem's anger is a timer and its target: the dying player
    /// it is angry at ends both (`NeutralMob.playerDied`), even once the golem
    /// has lost sight of them, and anger at another mob stays.
    #[test]
    fn an_iron_golems_timer_and_target_end_together() {
        for target in [Some(Who::Player), None] {
            let mut golem = mob(Species::IronGolem);
            golem.extra.anger = 300;
            golem.extra.angry_at = Some(Who::Player);
            golem.ai.target = target;
            golem.ai.last_hurt_by = Some(Who::Player);
            forgive_dead_player(&mut golem);
            assert_eq!(golem.extra.anger, 0, "{target:?}");
            assert_eq!(golem.extra.angry_at, None, "{target:?}");
            assert_eq!(golem.ai.target, None, "{target:?}");
            assert_eq!(golem.ai.last_hurt_by, None, "{target:?}");
        }

        let mut golem = mob(Species::IronGolem);
        golem.extra.anger = 300;
        golem.extra.angry_at = Some(Who::Mob(7));
        golem.ai.target = Some(Who::Mob(7));
        forgive_dead_player(&mut golem);
        assert_eq!(golem.extra.anger, 300, "anger at another mob stays");
        assert_eq!(golem.ai.target, Some(Who::Mob(7)));
    }
}
#[cfg(test)]
mod fox_screech_tests {
    use super::*;
    use crate::mobs::PlayerView;
    use crate::mobs::world::with_test_world;

    fn player_at(x: f64) -> PlayerView {
        crate::mobs::world::test_player(Vec3::new(x, 64.0, 0.5))
    }

    /// The (sound, volume) of 200 ambient sounds from one fox in `w`.
    fn sounds(w: &MobWorld<'_>, types: &crate::mobs::MobTypes) -> Vec<(&'static str, f32)> {
        let kind = std::sync::Arc::new(types.types["minecraft:fox"].clone());
        let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.0, 0.5), 0.0);
        let mut events = Vec::new();
        for _ in 0..200 {
            play_ambient(&mut m, w, &mut events);
        }
        events
            .into_iter()
            .filter_map(|e| match e {
                MobEvent::Sound(s, _, volume, _) => Some((s, volume)),
                _ => None,
            })
            .collect()
    }

    /// `Fox.getAmbientSound` and `playAmbientSound`: at night with nobody
    /// within 16 blocks, about one call in ten screeches at volume 2; by day,
    /// in the End, or with a player near, never.
    #[test]
    #[ignore = "daily"]
    fn a_fox_screeches_only_at_night_with_no_player_near() {
        assert!(
            with_test_world(&[], |w, types| {
                let mut night = w.clone();
                night.daylight = false;
                let alone = sounds(&night, types);
                assert_eq!(alone.len(), 200);
                let screeches: Vec<_> = alone
                    .iter()
                    .filter(|s| s.0 == "entity.fox.screech")
                    .collect();
                assert!(!screeches.is_empty(), "no screech in 200 night calls");
                assert!(screeches.len() < 60, "{} screeches", screeches.len());
                // Played by playAmbientSound itself at volume 2...
                assert!(screeches.iter().any(|s| s.1 == 2.0));
                // ...or picked again through Mob.playAmbientSound (makeSound, volume 1).
                assert!(screeches.iter().all(|s| s.1 == 2.0 || s.1 == 1.0));
                assert!(
                    alone
                        .iter()
                        .all(|s| s.0 == "entity.fox.screech" || s.0 == "entity.fox.ambient")
                );

                let by_day = sounds(w, types);
                assert!(by_day.iter().all(|s| s.0 == "entity.fox.ambient"));

                let mut end = night.clone();
                end.daylight = true;
                end.dimension_type =
                    sunrise_world::dimension_type::DimensionFacts::vanilla("minecraft:the_end")
                        .unwrap();
                assert!(
                    sounds(&end, types)
                        .iter()
                        .any(|s| s.0 == "entity.fox.screech")
                );

                let mut near = night.clone();
                near.player = Some(player_at(16.0));
                assert!(
                    sounds(&near, types)
                        .iter()
                        .all(|s| s.0 == "entity.fox.ambient")
                );

                let mut far = night.clone();
                far.player = Some(player_at(18.0));
                assert!(
                    sounds(&far, types)
                        .iter()
                        .any(|s| s.0 == "entity.fox.screech")
                );

                let mut spectator = night.clone();
                let mut p = player_at(2.0);
                p.spectator = true;
                spectator.player = Some(p);
                assert!(
                    sounds(&spectator, types)
                        .iter()
                        .any(|s| s.0 == "entity.fox.screech")
                );
            }),
            "vanilla data is missing"
        );
    }
}
#[cfg(test)]
mod freeze_tests {
    use super::*;
    use std::sync::Arc;

    /// `LivingEntity.aiStep`'s freezing, through `freeze_tick`: powder snow
    /// builds a mob's frozen ticks towards the 140 that freeze it, and at 140 a
    /// tick that falls on the 40-tick damage interval hurts it by 1. A skeleton
    /// answers `canFreeze` false, so it takes neither, and so does the stray (by
    /// tag), while the bogged, parched, wither skeleton and a zombie freeze.
    #[test]
    #[ignore = "daily"]
    fn a_skeleton_never_freezes() {
        crate::mobs::world::with_built_test_world(
            &[],
            |world, registry| {
                let stone = registry.default_state("minecraft:stone").unwrap();
                let snow = registry.default_state("minecraft:powder_snow").unwrap();
                for cx in -1..1 {
                    for cz in -1..1 {
                        world
                            .chunks
                            .insert((cx, cz), Arc::new(crate::chunk::Chunk::empty(cx, cz)));
                    }
                }
                for x in -4..4 {
                    for z in -4..4 {
                        world.set(x, 63, z, stone).unwrap();
                    }
                }
                // The mob stands in this block.
                world.set(0, 64, 0, snow).unwrap();
            },
            |w, types| {
                let frozen_with = |id: &str, ticks_frozen: i32, body: Option<&str>| {
                    let kind = Arc::new(types.types[id].clone());
                    let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.0, 0.5), 0.0);
                    m.ticks_frozen = ticks_frozen;
                    m.extra.set_body(body.map(Into::into));
                    // The freeze damage falls on a tick that is a multiple of 40.
                    m.age = 40;
                    let start = m.health;
                    // The block walk's FREEZE effect for the snow it stands in,
                    // followed by aiStep's freezing check.
                    walk_and_freeze(
                        &mut m,
                        w,
                        &mut crate::health::TestLevel::new(0).level(),
                        &mut Vec::new(),
                    );
                    (m.ticks_frozen, start - m.health)
                };
                let frozen = |id: &str, ticks_frozen: i32| frozen_with(id, ticks_frozen, None);
                // Powder snow builds no frozen ticks on a skeleton, and one
                // already frozen melts two ticks a tick instead of taking the
                // damage a fully frozen mob takes at 140.
                for skeleton in ["minecraft:skeleton", "minecraft:stray"] {
                    assert_eq!(frozen(skeleton, 0), (0, 0.0), "{skeleton}");
                    assert_eq!(frozen(skeleton, 140), (138, 0.0), "{skeleton} frozen");
                }
                // The bogged, parched and wither skeleton extend AbstractSkeleton,
                // not Skeleton, and freeze like a zombie.
                for sibling in [
                    "minecraft:bogged",
                    "minecraft:parched",
                    "minecraft:wither_skeleton",
                ] {
                    assert_eq!(frozen(sibling, 0), (1, 0.0), "{sibling}");
                    assert_eq!(frozen(sibling, 139), (140, 1.0), "{sibling} frozen");
                }
                // A zombie in the same block freezes, and at 140 takes the 1.
                assert_eq!(frozen("minecraft:zombie", 139), (140, 1.0));
                // SulfurCube.canFreeze: a cube carrying a block in its body does
                // not freeze; without one it freezes and takes the 1 like a zombie.
                assert_eq!(
                    frozen_with("minecraft:sulfur_cube", 0, Some("minecraft:stone")),
                    (0, 0.0)
                );
                assert_eq!(
                    frozen_with("minecraft:sulfur_cube", 140, Some("minecraft:stone")),
                    (138, 0.0)
                );
                assert_eq!(frozen("minecraft:sulfur_cube", 0), (1, 0.0));
                assert_eq!(frozen("minecraft:sulfur_cube", 139), (140, 1.0));
            },
        );
    }
}
#[cfg(test)]
mod frog_tests {
    use super::*;
    use crate::mobs::MobTypes;
    use crate::mobs::control::MoveKind;
    use std::sync::Arc;

    /// `Frog()`: `new SmoothSwimmingMoveControl<>(this, 85, 10, 0.02F, 0.1F, true)`.
    /// The frog's movement speed is 1.0, so the controller's 0.1 outside-water
    /// speed is what keeps a walking frog at vanilla's pace. The plain ground
    /// controller walks it ten times too fast, which is the jitter, the
    /// teleporting and the flying of #2213.
    #[test]
    fn a_frog_walks_at_the_vanilla_speed() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.local/sunrise-client")
            .join(sunrise_core::VANILLA_VERSION);
        if !root.join("entity-types.json").exists() {
            return;
        }
        let data = MobTypes::load(&root).unwrap();
        let kind = Arc::new(data.types.get("minecraft:frog").unwrap().clone());
        assert_eq!(kind.speed, 1.0, "the frog's movement speed attribute");
        let mut m = Mob::new(1, kind, Vec3::new(0.0, 4.0, 0.0), 0.0);
        register(&mut m);
        assert_eq!(
            m.ai.mov.kind,
            MoveKind::SmoothSwimming {
                max_turn_x: 85.0,
                max_turn_y: 10.0,
                in_water: 0.02,
                outside: 0.1,
                gravity: true,
            }
        );
    }
}
#[cfg(test)]
mod happy_ghast_ambient_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    #[ignore = "daily"]
    fn natural_happy_ghast_ambient_uses_entity_position() {
        let root = std::path::PathBuf::from(std::env::var_os("SUNRISE_TEST_RESOURCES").unwrap());
        let ran = crate::mobs::world::with_resource_test_world(
            &root,
            &[],
            true,
            true,
            |world, _| {
                world
                    .chunks
                    .insert((0, 0), Arc::new(crate::chunk::Chunk::empty(0, 0)));
            },
            |w, types| {
                for baby in [false, true] {
                    let kind = Arc::new(types.types["minecraft:happy_ghast"].clone());
                    let mut mob = Mob::new(1, kind, Vec3::new(10.5, 208.0, 10.5), 0.0);
                    mob.no_ai = true;
                    mob.no_gravity = true;
                    mob.persistent = true;
                    mob.extra.age = if baby { -24000 } else { 0 };
                    let sound = super::super::happy_ghast::sounds(&mob)[0];
                    let mut test_level = crate::health::TestLevel::new(0);
                    let level = &mut test_level.level();
                    let mut heard = false;
                    // Natural scheduling: no ambient counter is forced or reset here.
                    for _ in 0..1200 {
                        let mut events = Vec::new();
                        assert!(tick(&mut mob, w, level, &mut events));
                        for event in events {
                            if let MobEvent::Sound(name, at, _, _) = event
                                && name == sound
                            {
                                assert_eq!(at, [10.5, 208.0, 10.5], "baby={baby}");
                                heard = true;
                            }
                        }
                        if heard {
                            break;
                        }
                    }
                    assert!(heard, "no natural ambient event, baby={baby}");
                }
                // Entity.playSound plays nothing for a Silent entity.
                let kind = Arc::new(types.types["minecraft:happy_ghast"].clone());
                let mut mob = Mob::new(1, kind, Vec3::new(10.5, 208.0, 10.5), 0.0);
                mob.no_ai = true;
                mob.no_gravity = true;
                mob.persistent = true;
                mob.silent = true;
                let sound = super::super::happy_ghast::sounds(&mob)[0];
                let mut test_level = crate::health::TestLevel::new(0);
                let level = &mut test_level.level();
                for _ in 0..1200 {
                    let mut events = Vec::new();
                    assert!(tick(&mut mob, w, level, &mut events));
                    assert!(
                        !events
                            .iter()
                            .any(|e| matches!(e, MobEvent::Sound(name, ..) if *name == sound)),
                        "a Silent happy ghast is heard"
                    );
                }
            },
        );
        assert!(ran, "prepared-data callback did not run");
    }
}
#[cfg(test)]
mod hidden_absorption_promotion_tests {
    use super::*;
    use std::sync::Arc;

    /// #11384: a promoted hidden instance goes through `onEffectUpdated(effect,
    /// true)`, whose `refreshDirtyAttributes` clamps the absorption amount to the
    /// weaker effect's `max_absorption` (Absorption II's 8 down to I's 4).
    #[test]
    fn a_promoted_weaker_absorption_clamps_the_amount() {
        let mut kind = (*crate::mobs::sensor_scan_tests::kind()).clone();
        kind.id = "minecraft:pig".into();
        kind.species = Species::Pig;
        let mut m = Mob::new(203, Arc::new(kind), Vec3::ZERO, 0.0);
        m.add_effect("absorption", 600, 0);
        m.add_effect("absorption", 2, 1);
        assert_eq!(m.extra.effect_chains.len(), 1, "Absorption I waits");
        assert_eq!(
            (m.absorption, super::super::armor::max_absorption(&m)),
            (8.0, 8.0)
        );
        for _ in 0..3 {
            tick_effects(
                &mut m,
                crate::test_resources::server_loop_context(),
                &mut crate::health::TestLevel::new(0).level(),
                None,
            );
        }
        assert_eq!(m.extra.effects.len(), 1);
        assert_eq!(m.extra.effects[0].amplifier, 0, "Absorption I took over");
        assert_eq!(super::super::armor::max_absorption(&m), 4.0);
        assert_eq!(m.absorption, 4.0);
    }
}
#[cfg(test)]
mod hidden_speed_causal_tests {
    use super::*;
    use std::sync::Arc;
    fn mob() -> Mob {
        let mut kind = (*crate::mobs::sensor_scan_tests::kind()).clone();
        kind.id = "minecraft:pig".into();
        kind.species = Species::Pig;
        Mob::new(202, Arc::new(kind), Vec3::ZERO, 0.0)
    }
    #[test]
    fn zero_active_never_promotes_and_infinite_fallback_counts_once() {
        let mut m = mob();
        m.add_effect("speed", 200, 0);
        m.add_effect("speed", 0, 1);
        assert_eq!(m.extra.effect_chains.len(), 1);
        tick_effects(
            &mut m,
            crate::test_resources::server_loop_context(),
            &mut crate::health::TestLevel::new(0).level(),
            None,
        );
        assert!(m.extra.effects.is_empty() && m.extra.effect_chains.is_empty());
        m.add_effect("speed", -1, 0);
        m.add_effect("speed", 2, 1);
        tick_effects(
            &mut m,
            crate::test_resources::server_loop_context(),
            &mut crate::health::TestLevel::new(0).level(),
            None,
        );
        assert_eq!(
            m.extra
                .effects
                .iter()
                .map(|e| (e.id, e.duration, e.amplifier))
                .collect::<Vec<_>>(),
            [("minecraft:speed", 1, 1)]
        );
        assert_eq!(m.extra.effect_chains[0].duration, -1);
        tick_effects(
            &mut m,
            crate::test_resources::server_loop_context(),
            &mut crate::health::TestLevel::new(0).level(),
            None,
        );
        assert_eq!(
            m.extra
                .effects
                .iter()
                .map(|e| (e.id, e.duration, e.amplifier))
                .collect::<Vec<_>>(),
            [("minecraft:speed", -1, 0)]
        );
        tick_effects(
            &mut m,
            crate::test_resources::server_loop_context(),
            &mut crate::health::TestLevel::new(0).level(),
            None,
        );
        assert_eq!(
            m.extra
                .effects
                .iter()
                .map(|e| (e.id, e.duration, e.amplifier))
                .collect::<Vec<_>>(),
            [("minecraft:speed", -1, 0)]
        );
        assert!(m.extra.effect_chains.is_empty());
    }
    #[test]
    fn native_cancellation_drops_the_whole_chain_before_promotion() {
        struct Cancel(std::cell::Cell<usize>);
        impl crate::mobs::ModEffectTicks for Cancel {
            fn effect_expired(&self, _: u32, _: usize, _: i32, _: &mut bool) {}
            fn tick_mod_effect(
                &self,
                _: usize,
                m: &Mob,
                count: i32,
                amp: i32,
            ) -> crate::mobs::ModEffectTick {
                let (id, mob) = (m.extra.effects[0].id, m.core.id);
                assert_eq!((id, mob, amp), ("h202:cancel", 202, 1));
                assert!(count == 1 || count == 17);
                self.0.set(self.0.get() + 1);
                crate::mobs::ModEffectTick {
                    keep: false,
                    actions: Vec::new(),
                }
            }
        }
        for duration in [1, -1] {
            let mut m = mob();
            m.age = 17;
            m.add_effect("h202:cancel", 200, 0);
            if duration == -1 {
                // A loaded subtree can accompany an infinite active instance.
                m.extra.effects[0].duration = -1;
                let h = crate::effects::EffectInstance {
                    id: "h202:cancel",
                    registry_index: Some(0),
                    client_blend: (false, false),
                    duration: 200,
                    amplifier: 0,
                    ambient: false,
                    visible: true,
                    show_icon: true,
                    hidden: None,
                };
                m.extra.effects[0].amplifier = 1;
                m.extra.effect_chains.push(h);
            } else {
                m.add_effect("h202:cancel", duration, 1);
            }
            // This fixture stands in for a registered mod effect at slot zero.
            m.extra.effects[0].registry_index = Some(0);
            let cancel = Cancel(std::cell::Cell::new(0));
            tick_effects(
                &mut m,
                crate::test_resources::server_loop_context(),
                &mut crate::health::TestLevel::new(0).level(),
                Some(&cancel),
            );
            assert_eq!(cancel.0.get(), 1);
            assert!(m.extra.effects.is_empty() && m.extra.effect_chains.is_empty());
        }
    }
}
#[cfg(test)]
mod hit_effect_tests {
    use super::*;
    use crate::mobs::world::with_test_world;
    use std::sync::Arc;

    /// The effects of a cave spider's bite, a bare-handed husk's blow and a
    /// wither skeleton's hit go to the `LivingEntity` the hit landed on:
    /// `doHurtTarget` tests `target instanceof LivingEntity`, not `Player`.
    /// Biting a mob carries the effect with the hit — poison for 140 ticks on
    /// normal, hunger for 140 (effective difficulty 1.5), wither for 200 —
    /// where the mob is hit 2. Without the fix each of these is a plain
    /// `AttackMob` and the mob keeps no effect at all (0 ticks).
    #[test]
    #[ignore = "daily"]
    fn a_melee_effect_rides_the_hit_onto_a_mob() {
        let cases = [
            ("minecraft:cave_spider", "minecraft:poison", 140),
            ("minecraft:husk", "minecraft:hunger", 140),
            ("minecraft:wither_skeleton", "minecraft:wither", 200),
        ];
        let mut carried: Vec<(&str, Option<(u32, &'static str, i32, i32)>)> = Vec::new();
        let mut strays: Vec<(&str, bool, bool)> = Vec::new();
        let ran = with_test_world(&[], |w, types| {
            for (kind, _, _) in cases {
                let mut m = Mob::new(
                    1,
                    Arc::new(types.types[kind].clone()),
                    Vec3::new(0.5, 64.0, 0.5),
                    0.0,
                );
                let (mut test_level, mut events) = (crate::health::TestLevel::new(0), Vec::new());
                let level = &mut test_level.level();
                let mut cx = Cx {
                    w,
                    level,
                    events: &mut events,
                };
                do_hurt_target(&mut m, Who::Mob(2), &mut cx);
                carried.push((
                    kind,
                    events.iter().find_map(|e| match e {
                        MobEvent::AttackMobWithEffect {
                            target,
                            effect,
                            ticks,
                            amplifier,
                            ..
                        } => Some((*target, *effect, *ticks, *amplifier)),
                        _ => None,
                    }),
                ));
                strays.push((
                    kind,
                    events
                        .iter()
                        .any(|e| matches!(e, MobEvent::EffectPlayer { .. })),
                    events
                        .iter()
                        .any(|e| matches!(e, MobEvent::AttackMob { .. })),
                ));
            }
        });
        if !ran {
            return;
        }
        let expected: Vec<(&str, Option<(u32, &'static str, i32, i32)>)> = cases
            .iter()
            .map(|(kind, effect, ticks)| (*kind, Some((2, *effect, *ticks, 0))))
            .collect();
        assert_eq!(carried, expected);
        for (kind, on_player, effectless) in strays {
            assert!(!on_player, "{kind} left its effect on the player");
            assert!(!effectless, "{kind} sent a second, effectless hit");
        }
    }

    /// On easy the cave spider's poison timer is 0, so nothing rides the hit:
    /// the mob it bites takes the damage alone (`AttackMob`, no effect).
    #[test]
    #[ignore = "daily"]
    fn an_easy_cave_spiders_bite_carries_no_effect() {
        let mut out: Option<Vec<String>> = None;
        let ran = with_test_world(&[], |w, types| {
            let mut easy = w.clone();
            easy.difficulty = super::super::spawning::LocalDifficulty::new(1, 18000, 0, 0.0);
            let mut m = Mob::new(
                1,
                Arc::new(types.types["minecraft:cave_spider"].clone()),
                Vec3::new(0.5, 64.0, 0.5),
                0.0,
            );
            let (mut test_level, mut events) = (crate::health::TestLevel::new(0), Vec::new());
            let level = &mut test_level.level();
            let mut cx = Cx {
                w: &easy,
                level,
                events: &mut events,
            };
            do_hurt_target(&mut m, Who::Mob(2), &mut cx);
            out = Some(
                events
                    .iter()
                    .filter(|e| {
                        matches!(
                            e,
                            MobEvent::AttackMob { .. } | MobEvent::AttackMobWithEffect { .. }
                        )
                    })
                    .map(|e| match e {
                        MobEvent::AttackMob { target, .. } => format!("plain {target}"),
                        MobEvent::AttackMobWithEffect { effect, .. } => format!("effect {effect}"),
                        _ => unreachable!(),
                    })
                    .collect(),
            );
        });
        if !ran {
            return;
        }
        assert_eq!(out, Some(vec!["plain 2".to_owned()]));
    }
}
#[cfg(test)]
mod in_wall_tests {
    use super::{Aabb, ShapeOp, Vec3, VoxelShape, in_wall};

    #[test]
    fn a_suffocating_partial_shape_must_reach_the_eye() {
        let slab = VoxelShape::from_box(Aabb::new(Vec3::ZERO, Vec3::new(1.0, 0.5, 1.0))).unwrap();
        let intersects = |x, y, z, eye: &Aabb| {
            (x, y, z) == (0, 0, 0)
                && slab
                    .join_is_not_empty(&VoxelShape::from_box(*eye).unwrap(), ShapeOp::AND)
                    .unwrap()
        };
        assert!(in_wall(0.6, [0.5, 0.25, 0.5], intersects));
        assert!(!in_wall(0.6, [0.5, 0.75, 0.5], intersects));
    }

    /// `Entity.isInWall` has no width guard (#5872): a hoglin (1.3965 wide)
    /// whose eye is in a solid block, or whose 1.117-wide eye box reaches a
    /// neighbouring wall column, takes in-wall damage like a narrow mob.
    #[test]
    fn wide_mobs_suffocate_by_the_eye_box() {
        let wall = |x: i32, y: i32, z: i32, eye: &Aabb| {
            x >= 0
                && VoxelShape::block()
                    .moved(Vec3::new(f64::from(x), f64::from(y), f64::from(z)))
                    .join_is_not_empty(&VoxelShape::from_box(*eye).unwrap(), ShapeOp::AND)
                    .unwrap()
        };
        // Eye inside the wall: hoglin and zombie (0.6) alike.
        assert!(in_wall(1.3965, [0.5, 64.5, 0.5], wall));
        assert!(in_wall(0.6, [0.5, 64.5, 0.5], wall));
        // Eye in air at x=-0.2: the zombie's 0.48 box (-0.44..0.04) clips
        // x=0, and the hoglin's wider box does too.
        assert!(in_wall(0.6, [-0.2, 64.5, 0.5], wall));
        // At x=-0.3 the zombie's box (-0.54..-0.06) clears the wall; the
        // hoglin's half-width 0.5586 (-0.8586..0.2586) does not.
        assert!(!in_wall(0.6, [-0.3, 64.5, 0.5], wall));
        assert!(in_wall(1.3965, [-0.3, 64.5, 0.5], wall));
        // Open air.
        assert!(!in_wall(1.3965, [-3.0, 64.5, 0.5], wall));
        // A box edge exactly on the wall face only touches it.
        assert!(!in_wall(1.0, [-0.4, 64.5, 0.5], wall));
    }
}
#[cfg(test)]
mod inside_walk_tests {
    use super::*;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    /// What the test's fire does, as a part's callback would: it queues a push
    /// and a wither effect, and can kill or panic on later contacts. The
    /// mod_api dispatch hop this stands for is the player's, the item's and the
    /// the projectile's tests' to prove; the mob tests here prove the walk, its
    /// arms, the flush and the containment.
    /// Each fixture installs the hook and resolves effects in its own process.
    static CONTACTS: Mutex<Vec<[i32; 3]>> = Mutex::new(Vec::new());
    static KILL_AFTER: AtomicUsize = AtomicUsize::new(usize::MAX);
    static PANIC_AFTER: AtomicUsize = AtomicUsize::new(usize::MAX);
    static ENABLED: AtomicBool = AtomicBool::new(false);
    std::thread_local! {
        static KILL_DAMAGE: std::cell::Cell<Option<mod_api::DamageTypeKey>> = const { std::cell::Cell::new(None) };
    }

    fn in_contact_test_process(test: &str) -> bool {
        const CHILD: &str = "SUNRISE_TEST_MOB_CONTACT_CHILD";
        let module = module_path!().split_once("::").unwrap().1;
        let name = format!("{module}::{test}");
        if std::env::var_os(CHILD).is_some_and(|value| value == name.as_str()) {
            return true;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([&name, "--exact", "--include-ignored", "--test-threads=1"])
            .env(CHILD, &name)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("test result: ok. 1 passed;"),
            "{name} failed in its own process:\n{stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        false
    }

    fn reset(kill: usize, panic: usize, enabled: bool) {
        mod_api::__private::resolve_effects(
            sunrise_game_data::potions::all_effects()
                .map(|def| sunrise_game_data::potions::namespaced(def.id)),
            |id| sunrise_game_data::potions::effect(id).map(|e| e.index),
            |_| true,
        )
        .unwrap();
        CONTACTS.lock().unwrap().clear();
        KILL_AFTER.store(kill, Ordering::SeqCst);
        PANIC_AFTER.store(panic, Ordering::SeqCst);
        ENABLED.store(enabled, Ordering::SeqCst);
    }

    /// What the fire's callback does, as a part's would.
    fn fire_like_a_part(
        at: sunrise_core::position::BlockPos,
        effects: &mut mod_api::InsideEffects,
    ) {
        let mut contacts = CONTACTS.lock().unwrap();
        contacts.push([at.x, at.y, at.z]);
        let seen = contacts.len();
        drop(contacts);
        if seen > PANIC_AFTER.load(Ordering::SeqCst) {
            panic!("an entity_inside part panics");
        }
        if seen > KILL_AFTER.load(Ordering::SeqCst) {
            effects.run_after(mod_api::InsideEffect::Freeze, |view| {
                view.hurt("minecraft:generic", 1000.0);
            });
        }
        effects.run_after(mod_api::InsideEffect::Freeze, |view| {
            view.push([0.5, 0.0, 0.0]);
        });
        let wither =
            mod_api::__private::effect_key("minecraft:wither").expect("an effect key resolves");
        effects.run_after(mod_api::InsideEffect::Freeze, move |view| {
            view.add_effect(wither, 40, 0);
        });
    }

    fn install_walk_hooks() {
        let _ = crate::block_contact::HOOKS.set(crate::block_contact::Hooks {
            step_listens: |_| false,
            step_on: |_, _, _| Vec::new(),
            any_inside: || ENABLED.load(Ordering::SeqCst),
            inside_listens: |_| ENABLED.load(Ordering::SeqCst),
            pass_listens: |_| false,
            fall_listens: |_| false,
            bounce_listens: |_| false,
            fall_on: |_, _, _, _, _, _| {},
            bounce_on: |_, _, _, _, _| {},
            // The production binding's own shape: each part's callback staged
            // into its own collector and absorbed only on normal return.
            inside_fire: |_level, _dimension, _entity, _kind, _state, at, _precise, effects| {
                effects.stage("mob-inside-walk-test", |staged| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        fire_like_a_part(at, staged);
                    }))
                    .is_ok()
                });
            },
            state_to_api: |_| None,
            state_to_engine: |_| None,
        });
    }

    /// The tests' mob: a zombie whose move crosses two stone blocks.
    fn mob_at_move(types: &super::super::MobTypes) -> Mob {
        let kind = Arc::new(types.types["minecraft:zombie"].clone());
        let mut mob = Mob::new(1, kind, Vec3::new(2.5, 64.0, 1.5), 0.0);
        mob.previous = Vec3::new(0.5, 64.0, 1.5);
        mob
    }

    /// The fire's pushes and its wither effect reach the mob in its own tick,
    /// one contact a block, in the shared walk's order.
    #[test]
    #[ignore = "daily"]
    fn a_part_pushes_a_mob_once_a_block_in_walk_order() {
        if !in_contact_test_process("a_part_pushes_a_mob_once_a_block_in_walk_order") {
            return;
        }
        reset(usize::MAX, usize::MAX, true);
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            |world, registry| {
                world.chunks.insert(
                    (0, 0),
                    std::sync::Arc::new(crate::chunk::Chunk::empty(0, 0)),
                );
                let stone = registry.default_state("minecraft:stone").unwrap();
                for x in [1, 2] {
                    world.set(x, 64, 1, stone).unwrap();
                }
                install_walk_hooks();
            },
            |w, types| {
                let mut mob = mob_at_move(types);
                let mut level = crate::health::TestLevel::new(0);
                let mut events = Vec::new();
                let before = mob.core.velocity.x;
                crate::block_contact::in_level(
                    crate::parallel::TickThread::mint(),
                    Some("minecraft:overworld"),
                    || {
                        effects_from_blocks(&mut mob, w, &mut level.level(), &mut events);
                    },
                );
                assert_eq!(
                    *CONTACTS.lock().unwrap(),
                    vec![[1, 64, 1], [2, 64, 1]],
                    "one contact a block, in the walk's order"
                );
                assert!(
                    (mob.core.velocity.x - before - 1.0).abs() < 1e-9,
                    "both pushes reached the mob"
                );
                assert!(
                    mob.extra
                        .effects
                        .iter()
                        .any(|effect| effect.id == "minecraft:wither" && effect.duration == 40),
                    "the wither effect reached the mob's own list"
                );
                assert!(crate::block_contact::take_pending().is_empty());
            },
        );
        assert!(ran, "the vanilla test resources must be available");
    }

    /// A killing write stops the mob's flush: the walk still reaches both
    /// blocks, the writes after the death never apply.
    #[test]
    #[ignore = "daily"]
    fn a_killing_write_stops_the_mobs_flush() {
        if !in_contact_test_process("a_killing_write_stops_the_mobs_flush") {
            return;
        }
        let ran = crate::mobs::world::with_built_contact_test_world(
            |world, registry| {
                reset(0, usize::MAX, true);
                world.chunks.insert(
                    (0, 0),
                    std::sync::Arc::new(crate::chunk::Chunk::empty(0, 0)),
                );
                let stone = registry.default_state("minecraft:stone").unwrap();
                for x in [1, 2] {
                    world.set(x, 64, 1, stone).unwrap();
                }
                install_walk_hooks();
            },
            |w, types, generic| {
                KILL_DAMAGE.set(Some(generic));
                let mut mob = mob_at_move(types);
                let mut level = crate::health::TestLevel::new(0);
                let mut events = Vec::new();
                let before = mob.core.velocity.x;
                crate::block_contact::in_level(
                    crate::parallel::TickThread::mint(),
                    Some("minecraft:overworld"),
                    || {
                        effects_from_blocks(&mut mob, w, &mut level.level(), &mut events);
                    },
                );
                assert_eq!(CONTACTS.lock().unwrap().len(), 2);
                assert!(!mob.alive(), "the killing write applied");
                assert_eq!(
                    mob.core.velocity.x.to_bits(),
                    before.to_bits(),
                    "the writes after the death never apply"
                );
                assert!(!mob.has_effect("minecraft:wither"));
            },
        );
        assert!(ran, "the vanilla test resources must be available");
    }

    /// A panicking part is contained mid-walk: the mob's tick answers, its
    /// state keeps what it had, and the level host still answers after (the
    /// lifted rows themselves are #2285's restoration, its own tests'; the
    /// item batch test proves the lifted pair end to end).
    #[test]
    #[ignore = "daily"]
    fn a_panicking_part_leaves_the_mobs_tick_restored() {
        if !in_contact_test_process("a_panicking_part_leaves_the_mobs_tick_restored") {
            return;
        }
        reset(usize::MAX, 0, true);
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            |world, registry| {
                world.chunks.insert(
                    (0, 0),
                    std::sync::Arc::new(crate::chunk::Chunk::empty(0, 0)),
                );
                let stone = registry.default_state("minecraft:stone").unwrap();
                for x in [1, 2] {
                    world.set(x, 64, 1, stone).unwrap();
                }
                install_walk_hooks();
            },
            |w, types| {
                let mut mob = mob_at_move(types);
                let mut level = crate::health::TestLevel::new(0);
                let mut events = Vec::new();
                let before = mob.core.velocity.x;
                crate::block_contact::in_level(
                    crate::parallel::TickThread::mint(),
                    Some("minecraft:overworld"),
                    || {
                        effects_from_blocks(&mut mob, w, &mut level.level(), &mut events);
                    },
                );
                assert_eq!(
                    CONTACTS.lock().unwrap().len(),
                    2,
                    "both contacts reached the fire; each panic was contained"
                );
                assert!(mob.alive(), "the mob's tick answered");
                assert!(
                    (mob.core.velocity.x - before).abs() < 1e-9,
                    "the panicking callback's staged writes never applied"
                );
                assert!(
                    level.level().random().next_int_bound(2).is_ok(),
                    "the level host still answers"
                );
            },
        );
        assert!(ran, "the vanilla test resources must be available");
    }

    /// Without a listening part the walk runs its vanilla moments only:
    /// nothing of the part plumbing applies, exactly what main did with no
    /// listener.
    #[test]
    #[ignore = "daily"]
    fn a_mob_without_a_part_keeps_vanilla_behavior() {
        if !in_contact_test_process("a_mob_without_a_part_keeps_vanilla_behavior") {
            return;
        }
        reset(usize::MAX, usize::MAX, false);
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            |world, registry| {
                world.chunks.insert(
                    (0, 0),
                    std::sync::Arc::new(crate::chunk::Chunk::empty(0, 0)),
                );
                let stone = registry.default_state("minecraft:stone").unwrap();
                for x in [1, 2] {
                    world.set(x, 64, 1, stone).unwrap();
                }
                install_walk_hooks();
            },
            |w, types| {
                let mut mob = mob_at_move(types);
                let mut level = crate::health::TestLevel::new(0);
                let mut events = Vec::new();
                let before = (mob.core.velocity.x, mob.health, mob.extra.effects.len());
                crate::block_contact::in_level(
                    crate::parallel::TickThread::mint(),
                    Some("minecraft:overworld"),
                    || {
                        effects_from_blocks(&mut mob, w, &mut level.level(), &mut events);
                    },
                );
                assert_eq!(
                    (mob.core.velocity.x, mob.health, mob.extra.effects.len()),
                    before,
                    "no writes without a part"
                );
                assert!(CONTACTS.lock().unwrap().is_empty());
                assert!(crate::block_contact::take_pending().is_empty());
            },
        );
        assert!(ran, "the vanilla test resources must be available");
    }

    /// The walk's block order on a diagonal move is vanilla's own sweep: the
    /// x cells of the move come before the z cells the box enters.
    #[test]
    #[ignore = "daily"]
    fn a_diagonal_move_walks_blocks_in_vanillas_order() {
        if !in_contact_test_process("a_diagonal_move_walks_blocks_in_vanillas_order") {
            return;
        }
        reset(usize::MAX, usize::MAX, true);
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            |world, registry| {
                world.chunks.insert(
                    (0, 0),
                    std::sync::Arc::new(crate::chunk::Chunk::empty(0, 0)),
                );
                let stone = registry.default_state("minecraft:stone").unwrap();
                // A diagonal path: +x crosses [1] and [2], then +z crosses the
                // cell ahead.
                world.set(1, 64, 1, stone).unwrap();
                world.set(2, 64, 1, stone).unwrap();
                world.set(2, 64, 2, stone).unwrap();
                install_walk_hooks();
            },
            |w, types| {
                let kind = Arc::new(types.types["minecraft:zombie"].clone());
                let mut mob = Mob::new(1, kind, Vec3::new(2.5, 64.0, 2.5), 0.0);
                mob.previous = Vec3::new(0.5, 64.0, 0.5);
                let mut level = crate::health::TestLevel::new(0);
                let mut events = Vec::new();
                crate::block_contact::in_level(
                    crate::parallel::TickThread::mint(),
                    Some("minecraft:overworld"),
                    || {
                        effects_from_blocks(&mut mob, w, &mut level.level(), &mut events);
                    },
                );
                let contacts = CONTACTS.lock().unwrap().clone();
                let x_first: Vec<_> = contacts.iter().filter(|p| p[2] == 1).collect();
                let z_last: Vec<_> = contacts.iter().filter(|p| p[2] == 2).collect();
                assert_eq!(
                    x_first.len(),
                    2,
                    "the x cells of the move come first: {contacts:?}"
                );
                assert!(
                    contacts.iter().position(|p| p[2] == 2)
                        > contacts.iter().rposition(|p| p[2] == 1),
                    "the z cell the box enters comes after the x cells: {contacts:?}"
                );
                let _ = z_last;
            },
        );
        assert!(ran, "the vanilla test resources must be available");
    }

    /// #478: a part's `AddEffect` write is `LivingEntity.addEffect` on a mob,
    /// so a second write updates the one instance instead of listing it
    /// twice. The stored modifier `addEffect` adds is covered by
    /// `effect_modifier_tests`, which read no registry.
    #[test]
    #[ignore = "daily"]
    fn a_parts_add_effect_write_merges_into_one_instance() {
        if !in_contact_test_process("a_parts_add_effect_write_merges_into_one_instance") {
            return;
        }
        reset(usize::MAX, usize::MAX, false);
        let mut mob = Mob::new(1, crate::mobs::sensor_scan_tests::kind(), Vec3::ZERO, 0.0);
        let mut level = crate::health::TestLevel::new(0);
        let wither = mod_api::__private::effect_key("minecraft:wither").expect("a resolved key");
        let ran = crate::mobs::world::with_test_world(&[], |w, _| {
            let mut events = Vec::new();
            let mut effects = mod_api::InsideEffects::default();
            effects.advance_step(0);
            effects.run_after(mod_api::InsideEffect::Freeze, move |view| {
                view.add_effect(wither, 40, 1);
            });
            effects.run_after(mod_api::InsideEffect::Freeze, move |view| {
                view.add_effect(wither, 40, 0);
            });
            let mut level_guard = level.level();
            let mut access = MobInsideAccess {
                m: &mut mob,
                w,
                level: &mut level_guard,
                events: &mut events,
            };
            effects.apply_and_clear(&mut access);
        });
        assert!(ran, "the vanilla test resources must be available");
        assert_eq!(
            mob.extra.effects,
            vec![crate::mobs::StoredEffect::new("minecraft:wither", 40, 1)]
        );
    }
}
#[cfg(test)]
mod iron_golem_push_tests {
    use super::*;
    use crate::mobs::world::with_test_world;
    use std::sync::Arc;

    fn mob(id: u32, species: Species, category: &str) -> Mob {
        let mut kind = (*crate::mobs::sensor_scan_tests::kind()).clone();
        kind.species = species;
        kind.category = category.into();
        Mob::new(id, Arc::new(kind), Vec3::ZERO, 0.0)
    }

    /// `IronGolem.doPush`: a monster that is not a creeper and bumps the golem
    /// becomes its target one time in 20, and the draw is made for those alone,
    /// so a creeper or an animal leaves the golem's random alone.
    #[test]
    #[ignore = "daily"]
    fn an_iron_golem_targets_the_monster_that_bumps_it() {
        let mut test_level = crate::health::TestLevel::new(0);
        let level = &mut test_level.level();
        // CI has no prepared 26.3 data, so a world that does not build skips
        // the whole check rather than asserting the data exists.
        let mut hits = |victim: Mob| -> Option<u32> {
            let seen = victim.seen(None, &crate::items::Items::empty());
            let mut hits = 0;
            let ran = with_test_world(&[seen], |w, _| {
                let mut golem = mob(1, Species::IronGolem, "monster");
                for _ in 0..400 {
                    let mut events = Vec::new();
                    push_entities(&mut golem, w, level, &mut events);
                    if golem.ai.target.is_some() {
                        hits += 1;
                        golem.ai.target = None;
                    }
                }
            });
            ran.then_some(hits)
        };
        let Some(zombie) = hits(mob(2, Species::Zombie, "monster")) else {
            return;
        };
        assert!(
            zombie > 0,
            "a zombie that bumps the golem is taken as its target"
        );
        assert_eq!(
            hits(mob(3, Species::Creeper, "monster")),
            Some(0),
            "IronGolem.doPush never targets a creeper"
        );
        assert_eq!(
            hits(mob(4, Species::Cow, "creature")),
            Some(0),
            "a pushed animal is not an Enemy"
        );
    }
    /// #7309: a mob's melee hit is its attack damage attribute plus the
    /// `attack_damage` modifier of the held item (`Mob.doHurtTarget`), for
    /// every mob that holds a weapon. The modifiers are vanilla's, from the
    /// items' components in the data reports (iron axe 8, iron sword 5,
    /// diamond sword 6, stone sword 4, golden axe 6, trident 8, bow none).
    #[test]
    #[ignore = "daily"]
    fn a_held_weapon_adds_its_attack_damage_to_the_melee_hit() {
        // (mob, main hand, the item's attack_damage modifier)
        let cases: [(&str, Option<&str>, f32); 9] = [
            ("minecraft:vindicator", Some("minecraft:iron_axe"), 8.0),
            ("minecraft:vindicator", None, 0.0),
            ("minecraft:zombie", Some("minecraft:iron_sword"), 5.0),
            ("minecraft:zombie", Some("minecraft:diamond_sword"), 6.0),
            ("minecraft:zombie", None, 0.0),
            (
                "minecraft:wither_skeleton",
                Some("minecraft:stone_sword"),
                4.0,
            ),
            ("minecraft:skeleton", Some("minecraft:bow"), 0.0),
            ("minecraft:piglin_brute", Some("minecraft:golden_axe"), 6.0),
            ("minecraft:drowned", Some("minecraft:trident"), 8.0),
        ];
        let mut got = Vec::new();
        let ran = with_test_world(&[], |w, types| {
            for (kind, hand, _) in cases {
                let mut m = Mob::new(
                    1,
                    Arc::new(types.types[kind].clone()),
                    Vec3::new(0.5, 64.0, 0.5),
                    0.0,
                );
                m.extra.set_main_hand(hand.map(Arc::from));
                let (mut test_level, mut events) = (crate::health::TestLevel::new(0), Vec::new());
                let mut cx = Cx {
                    w,
                    level: &mut test_level.level(),
                    events: &mut events,
                };
                do_hurt_target(&mut m, Who::Player, &mut cx);
                got.push((
                    m.attrs.attack_damage,
                    events.iter().find_map(|e| match e {
                        MobEvent::AttackPlayer(amount, ..)
                        | MobEvent::AttackPlayerWithEffect { amount, .. } => Some(*amount),
                        _ => None,
                    }),
                ));
            }
        });
        if !ran {
            return;
        }
        for ((kind, hand, modifier), (base, hit)) in cases.iter().zip(got) {
            assert_eq!(hit, Some(base + modifier), "{kind} holding {hand:?}");
        }
    }
}
#[cfg(test)]
mod noai_breather_air_tests {
    use super::*;
    use std::sync::Arc;

    fn witness_26_3_rows() -> Vec<String> {
        let raw = std::env::var("SUNRISE_NOAI_BREATHER_AIR_WITNESS").expect(
            "run through tools/test_noai_breather_air_parity.py, which records the 26.3 witness",
        );
        let mut path = std::path::PathBuf::from(&raw);
        if path.is_dir() {
            path.push("noai_breather_air.txt");
        }
        let witness = std::fs::read_to_string(&path).unwrap_or_else(|err| {
            panic!(
                "failed to read {} (run tools/test_noai_breather_air_parity.py to record the 26.3 witness): {err}",
                path.display()
            )
        });
        witness
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_owned)
            .collect()
    }

    fn check(water: bool, no_ai: bool, initial: i32, expected: [i32; 2]) {
        check_species("minecraft:nautilus", water, no_ai, initial, expected);
    }

    fn check_species(id: &str, water: bool, no_ai: bool, initial: i32, expected: [i32; 2]) {
        let build = |world: &mut crate::world::World,
                     registry: &sunrise_world::registry::BlockRegistry| {
            world
                .chunks
                .insert((0, 0), Arc::new(crate::chunk::Chunk::empty(0, 0)));
            if water {
                let state = registry.default_state("minecraft:water").unwrap();
                for x in 0..=4 {
                    for z in 0..=4 {
                        for y in 0..=8 {
                            world.set(x, y, z, state).unwrap();
                        }
                    }
                }
            }
        };
        let ran = crate::mobs::world::with_built_test_world(&[], build, |w, types| {
            let kind = Arc::new(types.types[id].clone());
            if id == "minecraft:nautilus" {
                assert!(kind.flags.needs_water);
            }
            assert!(
                w.entity_tag_bit(&kind, crate::items::EntityTypeTags::CAN_BREATHE_UNDER_WATER,)
            );
            let mut mob = Mob::new(1, kind, Vec3::new(2.5, 3.0, 2.5), 0.0);
            mob.no_ai = no_ai;
            mob.no_gravity = true;
            mob.persistent = true;
            mob.attrs.speed = 0.0;
            mob.health = 10.0;
            mob.air = initial;
            let mut test_level = crate::health::TestLevel::new(0);
            let mut events = Vec::new();
            for (index, expected) in expected.into_iter().enumerate() {
                assert!(tick(&mut mob, w, &mut test_level.level(), &mut events));
                assert_eq!(mob.age, (index + 1) as u32);
                assert_eq!(mob.fluids.eye_in_water, water);
                assert_eq!(mob.health, 10.0);
                assert_eq!(mob.no_ai, no_ai);
                assert_eq!(
                    mob.air,
                    expected,
                    "{id} water={water}, NoAI={no_ai}, initial={initial}, tick={}",
                    index + 1
                );
            }
        });
        assert!(ran, "prepared mob data must run the {id} full-tick fixture");
    }

    /// `Nautilus.baseTick`: NoAI skips only handleAirSupply; super.baseTick
    /// still refills a breathing mob by four, capped at300.
    #[test]
    #[ignore = "daily"]
    fn noai_nautilus_keeps_superclass_refill_in_both_media() {
        for water in [false, true] {
            check(water, true, 300, [300, 300]);
            check(water, true, 100, [104, 108]);
        }
    }

    /// Vanilla 26.3 (witness recorded by `tools/test_noai_breather_air_parity.py`): `LivingEntity.baseTick`
    /// refills only while the air is below the maximum, so a NoAI axolotl or nautilus
    /// loaded above it keeps its air across full mob ticks, and one just below tops up to it.
    #[test]
    #[ignore = "run by tools/test_noai_breather_air_parity.py"]
    fn noai_breathers_keep_air_above_their_maximum() {
        let rows = witness_26_3_rows();
        let mut checked = 0usize;
        for (species, max) in [("axolotl", 6000), ("nautilus", 300)] {
            let id = format!("minecraft:{species}");
            for (water, scene) in [(false, "0"), (true, "1")] {
                for initial in [max + 1, 32767, max - 6] {
                    let initial_str = initial.to_string();
                    let row = rows
                        .iter()
                        .find(|line| {
                            let mut cols = line.split_ascii_whitespace();
                            cols.next() == Some(species)
                                && cols.next() == Some(scene)
                                && cols.next() == Some("0")
                                && cols.next() == Some(initial_str.as_str())
                        })
                        .unwrap_or_else(|| {
                            panic!(
                                "missing 26.3 witness row for {species} scene={scene} air={initial}"
                            )
                        });
                    let cols: Vec<&str> = row.split_ascii_whitespace().collect();
                    let expected = [
                        cols[6].parse::<i32>().unwrap(),
                        cols[9].parse::<i32>().unwrap(),
                    ];
                    check_species(&id, water, true, initial, expected);
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 12);
    }

    /// With AI, handleAirSupply still uses the pre-super air on land and
    /// writes300 in water. The NoAI exception must not alter that policy.
    #[test]
    #[ignore = "daily"]
    fn normal_nautilus_keeps_its_custom_handler() {
        check(false, false, 300, [299, 298]);
        check(false, false, 100, [99, 98]);
        check(true, false, 300, [300, 300]);
        check(true, false, 100, [300, 300]);
    }

    /// Vanilla 26.3 (`VanillaNoAiBreatherAirOracle`, `tools/test_noai_breather_air_parity.py`):
    /// a NoAI axolotl or nautilus loaded with a signed-short `Air`, ticked, saved, reloaded and
    /// ticked again, over dry air, water, bubble columns at the eye and feet, the breathing
    /// effects and a lethal in-wall hurt.
    #[test]
    #[ignore = "run by tools/test_noai_breather_air_parity.py"]
    fn noai_breathers_match_the_pinned_oracle() {
        use std::collections::HashMap;
        use sunrise_core::nbt::Tag;
        let root = std::path::PathBuf::from(std::env::var_os("SUNRISE_TEST_RESOURCES").unwrap());
        let water = |scene: i32| (1..=4).contains(&scene);
        let ran = crate::mobs::world::with_resource_test_world(
            &root,
            &[],
            true,
            true,
            |world, registry| {
                world
                    .chunks
                    .insert((0, 0), Arc::new(crate::chunk::Chunk::empty(0, 0)));
                for scene in 0..6 {
                    let x = 2 * scene;
                    let (eye, feet) = match scene {
                        1 => ("minecraft:water", "minecraft:water"),
                        2 => ("minecraft:bubble_column", "minecraft:bubble_column"),
                        3 => ("minecraft:bubble_column", "minecraft:water"),
                        4 => ("minecraft:water", "minecraft:bubble_column"),
                        5 => ("minecraft:stone", "minecraft:air"),
                        _ => ("minecraft:air", "minecraft:air"),
                    };
                    world
                        .set(x, 65, 2, registry.default_state(eye).unwrap())
                        .unwrap();
                    world
                        .set(x, 64, 2, registry.default_state(feet).unwrap())
                        .unwrap();
                }
            },
            |world, types| {
                let types: HashMap<String, Arc<crate::mobs::MobType>> = types
                    .types
                    .iter()
                    .map(|(id, kind)| (id.clone(), Arc::new(kind.clone())))
                    .collect();
                let saved_air = |tag: &Tag| match tag.get("Air") {
                    Some(Tag::Short(air)) => i32::from(*air),
                    other => panic!("no short Air: {other:?}"),
                };
                let mut rows = Vec::new();
                for (species, max) in [("axolotl", 6000), ("nautilus", 300)] {
                    let id = format!("minecraft:{species}");
                    let probe = Mob::new(1, types[&id].clone(), Vec3::ZERO, 0.0);
                    // The eye in block 65, the feet in block 64.
                    let y = 65.05 - probe.eye_height();
                    for scene in 0..6 {
                        for mask in 0..8 {
                            if scene == 5 && mask != 0 {
                                continue;
                            }
                            for air in [10, max - 6, max - 1, max, max + 1, 32767] {
                                let health = if scene == 5 { ",Health:1f" } else { "" };
                                let snbt = format!(
                                    "{{id:\"{id}\",Pos:[{}.5d,{y:?}d,2.5d],NoAI:1b,Air:{air}s{health}}}",
                                    2 * scene
                                );
                                let tag = sunrise_core::nbt::parse_snbt(&snbt).unwrap().0;
                                let mut first =
                                    crate::entity_nbt::mob_from_nbt(&tag, &types, 1, None).unwrap();
                                for (bit, effect) in [
                                    (1, "minecraft:water_breathing"),
                                    (2, "minecraft:conduit_power"),
                                    (4, "minecraft:breath_of_the_nautilus"),
                                ] {
                                    if mask & bit != 0 {
                                        first.add_effect(effect, 100, 0);
                                    }
                                }
                                let loaded = first.air;
                                let tick = |mob: &mut Mob| {
                                    base_tick(
                                        mob,
                                        world,
                                        &mut crate::health::TestLevel::new(0).level(),
                                        &mut Vec::new(),
                                    );
                                    assert_eq!(
                                        mob.fluids.eye_in_water,
                                        water(scene),
                                        "fixture immersion"
                                    );
                                    crate::entity_nbt::mob_to_nbt(
                                        mob,
                                        [1, 2, 3, 4],
                                        None,
                                        None,
                                        |_| None,
                                        &Default::default(),
                                    )
                                };
                                let saved = tick(&mut first);
                                let ticked = first.air;
                                let mut second =
                                    crate::entity_nbt::mob_from_nbt(&saved, &types, 1, None)
                                        .unwrap();
                                let reloaded = second.air;
                                let again = tick(&mut second);
                                rows.push(format!(
                                    "{species} {scene} {mask} {air} {:016x} {loaded} {ticked} {} {reloaded} {} {:08x}",
                                    y.to_bits(),
                                    saved_air(&saved),
                                    saved_air(&again),
                                    first.health.to_bits()
                                ));
                            }
                        }
                    }
                }
                if let Some(path) = std::env::var_os("SUNRISE_NOAI_BREATHER_AIR_OUTPUT") {
                    std::fs::write(path, rows.join("\n") + "\n").unwrap();
                }
                let expected = witness_26_3_rows();
                assert_eq!(expected.len(), 2 * (5 * 8 + 1) * 6);
                assert_eq!(rows.len(), expected.len());
                for (index, (actual, expected)) in rows.iter().zip(expected.iter()).enumerate() {
                    assert_eq!(
                        actual.as_str(),
                        expected.as_str(),
                        "26.3 NoAI breather air row {index} diverged"
                    );
                }
            },
        );
        assert!(ran, "prepared resources must run the NoAI breather fixture");
    }
}
#[cfg(test)]
mod noai_ridden_tests {
    use super::*;
    use std::sync::Arc;

    const WITNESS_ENV: &str = "SUNRISE_NOAI_RIDDEN_TRAVEL_WITNESS";

    struct WitnessRow<'a> {
        case: &'a str,
        saddled: bool,
        no_ai: bool,
        client_auth: bool,
        init_vx: f64,
        init_vy: f64,
        init_vz: f64,
        forward: f32,
        strafe: f32,
        rider_yaw: f32,
        rider_pitch: f32,
        tick: u32,
        px: u64,
        py: u64,
        pz: u64,
        vx: u64,
        vy: u64,
        vz: u64,
        yaw: u32,
        pitch: u32,
        body_yaw: u32,
        head_yaw: u32,
        on_ground: bool,
    }

    struct ActiveCase<'a> {
        case: &'a str,
        mob: Mob,
        level: crate::health::TestLevel,
        events: Vec<MobEvent>,
        last_tick: u32,
    }

    fn parse_bool(s: &str) -> bool {
        match s {
            "0" => false,
            "1" => true,
            other => panic!("unexpected bool token {other:?}"),
        }
    }

    fn parse_f64_bits(s: &str) -> u64 {
        u64::from_str_radix(s, 16).unwrap_or_else(|e| panic!("bad f64 hex {s:?}: {e}"))
    }

    fn parse_f32_bits(s: &str) -> u32 {
        u32::from_str_radix(s, 16).unwrap_or_else(|e| panic!("bad f32 hex {s:?}: {e}"))
    }

    fn parse_witness(text: &str) -> Vec<WitnessRow<'_>> {
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| {
                let c: Vec<&str> = line.split('\t').collect();
                assert_eq!(c.len(), 23, "unexpected column count: {line}");
                WitnessRow {
                    case: c[0],
                    saddled: parse_bool(c[1]),
                    no_ai: parse_bool(c[2]),
                    client_auth: parse_bool(c[3]),
                    init_vx: f64::from_bits(parse_f64_bits(c[4])),
                    init_vy: f64::from_bits(parse_f64_bits(c[5])),
                    init_vz: f64::from_bits(parse_f64_bits(c[6])),
                    forward: f32::from_bits(parse_f32_bits(c[7])),
                    strafe: f32::from_bits(parse_f32_bits(c[8])),
                    rider_yaw: f32::from_bits(parse_f32_bits(c[9])),
                    rider_pitch: f32::from_bits(parse_f32_bits(c[10])),
                    tick: c[11].parse().unwrap(),
                    px: parse_f64_bits(c[12]),
                    py: parse_f64_bits(c[13]),
                    pz: parse_f64_bits(c[14]),
                    vx: parse_f64_bits(c[15]),
                    vy: parse_f64_bits(c[16]),
                    vz: parse_f64_bits(c[17]),
                    yaw: parse_f32_bits(c[18]),
                    pitch: parse_f32_bits(c[19]),
                    body_yaw: parse_f32_bits(c[20]),
                    head_yaw: parse_f32_bits(c[21]),
                    on_ground: parse_bool(c[22]),
                }
            })
            .collect()
    }

    /// Vanilla 26.3 parity (#3040): a ridden NoAI donkey matches the vanilla 26.3 witness
    /// `tools/test_noai_ridden_travel_parity.py` records bit-for-bit.
    #[test]
    #[ignore = "run by tools/test_noai_ridden_travel_parity.py"]
    fn a_ridden_noai_donkey_travels_and_turns_with_its_rider() {
        let witness_path = std::env::var(WITNESS_ENV).unwrap_or_else(|_| {
            panic!(
                "{WITNESS_ENV} is not set; run through tools/test_noai_ridden_travel_parity.py, which records the witness"
            )
        });
        let witness_file = {
            let path = std::path::PathBuf::from(&witness_path);
            if path.is_dir() {
                path.join("noai_ridden_travel.tsv")
            } else {
                path
            }
        };
        let witness = std::fs::read_to_string(&witness_file).unwrap_or_else(|err| {
            panic!(
                "could not read {} (from {WITNESS_ENV}): {err}; run through tools/test_noai_ridden_travel_parity.py",
                witness_file.display()
            )
        });
        let rows = parse_witness(&witness);
        assert!(!rows.is_empty(), "26.3 witness must not be empty");
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            |world, registry| {
                world
                    .chunks
                    .insert((0, 0), Arc::new(crate::chunk::Chunk::empty(0, 0)));
                let stone = registry.default_state("minecraft:stone").unwrap();
                for x in 0..16 {
                    for z in 0..16 {
                        world.set(x, 63, z, stone).unwrap();
                    }
                }
            },
            |w, types| {
                let kind = Arc::new(types.types["minecraft:donkey"].clone());
                let mut active: Option<ActiveCase<'_>> = None;
                for row in &rows {
                    if active.as_ref().is_none_or(|a| a.case != row.case) {
                        assert_eq!(row.tick, 1, "{}: first tick must be 1", row.case);
                        let mut mob = Mob::new(1, kind.clone(), Vec3::new(8.5, 64.0, 8.5), 0.0);
                        mob.no_ai = row.no_ai;
                        mob.persistent = true;
                        mob.extra.tame = true;
                        if row.saddled {
                            mob.set_saddle(Some(crate::items::ItemStack::new(
                                "minecraft:saddle",
                                1,
                            )));
                        }
                        mob.core.velocity = Vec3::new(row.init_vx, row.init_vy, row.init_vz);
                        active = Some(ActiveCase {
                            case: row.case,
                            mob,
                            level: crate::health::TestLevel::new(0),
                            events: Vec::new(),
                            last_tick: 0,
                        });
                    }
                    let state = active.as_mut().unwrap();
                    assert_eq!(
                        row.tick,
                        state.last_tick + 1,
                        "{}: contiguous ticks",
                        row.case
                    );
                    state.last_tick = row.tick;
                    state.mob.rider = Some(super::super::equine::Rider {
                        forward: row.forward,
                        strafe: row.strafe,
                        yaw: row.rider_yaw,
                        pitch: row.rider_pitch,
                        client: row.client_auth,
                        ..Default::default()
                    });
                    assert!(tick(
                        &mut state.mob,
                        w,
                        &mut state.level.level(),
                        &mut state.events
                    ));
                    let ctx = format!("{} tick {}", row.case, row.tick);
                    assert_eq!(state.mob.core.position.x.to_bits(), row.px, "{ctx}: px");
                    assert_eq!(state.mob.core.position.y.to_bits(), row.py, "{ctx}: py");
                    assert_eq!(state.mob.core.position.z.to_bits(), row.pz, "{ctx}: pz");
                    assert_eq!(state.mob.core.velocity.x.to_bits(), row.vx, "{ctx}: vx");
                    assert_eq!(state.mob.core.velocity.y.to_bits(), row.vy, "{ctx}: vy");
                    assert_eq!(state.mob.core.velocity.z.to_bits(), row.vz, "{ctx}: vz");
                    assert_eq!(state.mob.yaw.to_bits(), row.yaw, "{ctx}: yaw");
                    assert_eq!(state.mob.head_pitch.to_bits(), row.pitch, "{ctx}: pitch");
                    assert_eq!(
                        state.mob.body_yaw.to_bits(),
                        row.body_yaw,
                        "{ctx}: body_yaw"
                    );
                    assert_eq!(
                        state.mob.head_yaw.to_bits(),
                        row.head_yaw,
                        "{ctx}: head_yaw"
                    );
                    assert_eq!(
                        state.mob.ground.on_ground, row.on_ground,
                        "{ctx}: on_ground"
                    );
                }
            },
        );
        assert!(ran, "vanilla data is missing");
    }
}
#[cfg(test)]
mod noai_species_step_tests {
    use super::*;
    use std::sync::Arc;

    /// `Bee.aiStep`, `WanderingTrader.aiStep`, `Guardian.aiStep` and `Camel.tick` run without
    /// AI: one tick counts a NoAI bee's `CannotEnterHiveTicks` and a trader's `DespawnDelay`
    /// down, flops a guardian on land, and stands a camel sitting in water up (vanilla 26.3,
    /// #2658).
    #[test]
    #[ignore = "daily"]
    fn noai_mobs_still_run_their_own_ai_step() {
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            |world, registry| {
                for cx in 0..2 {
                    world
                        .chunks
                        .insert((cx, 0), Arc::new(crate::chunk::Chunk::empty(cx, 0)));
                }
                let stone = registry.default_state("minecraft:stone").unwrap();
                let water = registry.default_state("minecraft:water").unwrap();
                for x in 0..32 {
                    for z in 0..16 {
                        world.set(x, 63, z, stone).unwrap();
                    }
                }
                world.set(24, 64, 8, water).unwrap();
            },
            |w, types| {
                let mob = |id: &str, x: f64| {
                    let kind = Arc::new(types.types[id].clone());
                    let mut m = Mob::new(1, kind, Vec3::new(x, 64.0, 8.5), 0.0);
                    m.no_ai = true;
                    m.persistent = true;
                    m.ground.on_ground = true;
                    m
                };
                let (mut level, mut events) = (crate::health::TestLevel::new(0), Vec::new());
                let mut bee = mob("minecraft:bee", 2.5);
                super::super::bee::st(&mut bee).stay_out_of_hive = 20;
                assert!(tick(&mut bee, w, &mut level.level(), &mut events));
                assert_eq!(super::super::bee::get(&bee).unwrap().stay_out_of_hive, 19);

                let mut trader = mob("minecraft:wandering_trader", 8.5);
                trader.extra.ints[5] = 20;
                assert!(tick(&mut trader, w, &mut level.level(), &mut events));
                assert_eq!(trader.extra.ints[5], 19);

                let mut guardian = mob("minecraft:guardian", 14.5);
                assert!(tick(&mut guardian, w, &mut level.level(), &mut events));
                assert_eq!(guardian.core.velocity.y, 0.5);
                assert!(!guardian.ground.on_ground);

                let mut camel = mob("minecraft:camel", 24.5);
                camel.extra.camel_sitting = true;
                assert!(tick(&mut camel, w, &mut level.level(), &mut events));
                assert!(camel.fluids.in_water);
                assert!(!super::super::camel::sitting(&camel));
            },
        );
        assert!(ran, "vanilla data is missing");
    }

    /// A saved NoAI bee with an extreme hive and anger deadline ticks without overflowing.
    #[test]
    #[ignore = "daily"]
    fn a_saved_noai_bee_with_extreme_hive_and_anger_ticks() {
        use sunrise_core::nbt::Tag;
        let ran = crate::mobs::world::with_test_world(&[], |w, types| {
            let kind = Arc::new(types.types["minecraft:bee"].clone());
            let fresh = Mob::new(1, kind.clone(), Vec3::new(2.5, 64.0, 8.5), 0.0);
            let mut saved = crate::entity_nbt::mob_to_nbt(
                &fresh,
                [1, 2, 3, 4],
                None,
                None,
                |_| None,
                &Default::default(),
            );
            let Tag::Compound(map) = &mut saved else {
                panic!("a mob saves a compound");
            };
            map.insert("NoAI".into(), Tag::Byte(1));
            map.insert(
                "hive_pos".into(),
                Tag::IntArray(vec![i32::MIN, 64, i32::MIN]),
            );
            map.insert("anger_end_time".into(), Tag::Long(i64::MAX));
            let mob_types = std::collections::HashMap::from([(kind.id.clone(), kind)]);
            let mut bee = crate::entity_nbt::mob_from_nbt(&saved, &mob_types, 1, None).unwrap();
            assert!(bee.no_ai);
            bee.age = 19;
            let mut w = w.clone();
            w.game_time = -1;
            assert!(super::super::bee::angry(&bee, &w));
            let (mut level, mut events) = (crate::health::TestLevel::new(0), Vec::new());
            assert!(tick(&mut bee, &w, &mut level.level(), &mut events));
            let b = super::super::bee::get(&bee).unwrap();
            assert_eq!(b.hive, None, "a hive 2^31 blocks away is too far");
            assert_eq!(b.anger_end, i64::MAX);
        });
        assert!(ran, "vanilla data is missing");
    }

    /// A saved `TicksFrozen` at an int extreme thaws with Java's wrapping `Math.max(0, ticks - 2)`.
    #[test]
    #[ignore = "daily"]
    fn a_saved_noai_bee_with_extreme_ticks_frozen_thaws_like_vanilla() {
        use sunrise_core::nbt::Tag;
        let ran = crate::mobs::world::with_test_world(&[], |w, types| {
            let kind = Arc::new(types.types["minecraft:bee"].clone());
            let mob_types = std::collections::HashMap::from([(kind.id.clone(), kind.clone())]);
            for (saved_ticks, thawed) in [(i32::MIN, i32::MAX - 1), (i32::MAX, i32::MAX - 2)] {
                let fresh = Mob::new(1, kind.clone(), Vec3::new(2.5, 64.0, 8.5), 0.0);
                let mut saved = crate::entity_nbt::mob_to_nbt(
                    &fresh,
                    [1, 2, 3, 4],
                    None,
                    None,
                    |_| None,
                    &Default::default(),
                );
                let Tag::Compound(map) = &mut saved else {
                    panic!("a mob saves a compound");
                };
                map.insert("NoAI".into(), Tag::Byte(1));
                map.insert("TicksFrozen".into(), Tag::Int(saved_ticks));
                let mut bee = crate::entity_nbt::mob_from_nbt(&saved, &mob_types, 1, None).unwrap();
                assert!(bee.no_ai);
                assert_eq!(bee.ticks_frozen, saved_ticks);
                let (mut level, mut events) = (crate::health::TestLevel::new(0), Vec::new());
                tick(&mut bee, w, &mut level.level(), &mut events);
                assert_eq!(bee.ticks_frozen, thawed);
            }
        });
        assert!(ran, "vanilla data is missing");
    }
}
#[cfg(test)]
mod oxygen_bonus_tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use sunrise_core::nbt::Tag;

    #[derive(serde::Deserialize)]
    struct Witness {
        minecraft: String,
        cases: Vec<Case>,
    }

    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        entity: String,
        medium: String,
        effect: Option<String>,
        stored_oxygen_bonus_bits: Option<String>,
        ticks: u32,
        attributes: Vec<AttrRow>,
    }

    #[derive(serde::Deserialize)]
    struct AttrRow {
        id: String,
        base_bits: String,
    }

    fn saved_attributes(case: &Case) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        let medium = case.medium.as_str();
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            |world, registry| {
                world
                    .chunks
                    .insert((0, 0), Arc::new(crate::chunk::Chunk::empty(0, 0)));
                let block = match medium {
                    "air" => None,
                    "water" => Some("minecraft:water"),
                    "bubble_column" => Some("minecraft:bubble_column"),
                    other => panic!("unexpected medium {other}"),
                };
                if let Some(name) = block {
                    let state = registry.default_state(name).unwrap();
                    for x in 1..=3 {
                        for z in 1..=3 {
                            for y in 3..=8 {
                                world.set(x, y, z, state).unwrap();
                            }
                        }
                    }
                }
            },
            |w, types| {
                let kind = Arc::new(types.types[case.entity.as_str()].clone());
                let kind_map = HashMap::from([(case.entity.clone(), kind)]);
                let mut entries: Vec<(&str, Tag)> = vec![
                    ("id", Tag::String(case.entity.as_str().into())),
                    (
                        "Pos",
                        Tag::List(vec![
                            Tag::Double(2.5_f64.to_bits()),
                            Tag::Double(3.0_f64.to_bits()),
                            Tag::Double(2.5_f64.to_bits()),
                        ]),
                    ),
                    ("NoAI", Tag::Byte(1)),
                    ("NoGravity", Tag::Byte(1)),
                    ("PersistenceRequired", Tag::Byte(1)),
                ];
                if let Some(effect) = &case.effect {
                    entries.push((
                        "active_effects",
                        Tag::List(vec![Tag::compound([
                            ("id", Tag::String(effect.as_str().into())),
                            ("duration", Tag::Int(100)),
                            ("amplifier", Tag::Byte(0)),
                        ])]),
                    ));
                }
                if let Some(bits) = &case.stored_oxygen_bonus_bits {
                    let raw = u64::from_str_radix(bits, 16).unwrap();
                    entries.push((
                        "attributes",
                        Tag::List(vec![Tag::compound([
                            ("id", Tag::String("minecraft:oxygen_bonus".into())),
                            ("base", Tag::Double(raw)),
                        ])]),
                    ));
                }
                let input = Tag::compound(entries);
                let mut m = crate::entity_nbt::mob_from_nbt(&input, &kind_map, 1, None).unwrap();
                let (mut level, mut events) = (crate::health::TestLevel::new(0), Vec::new());
                for _ in 0..case.ticks {
                    assert!(tick(&mut m, w, &mut level.level(), &mut events));
                }
                if case.ticks > 0 {
                    assert_eq!(m.fluids.eye_in_water, medium != "air", "{}", case.name);
                }
                let tag = crate::entity_nbt::mob_to_nbt(
                    &m,
                    [1, 2, 3, 4],
                    None,
                    None,
                    |_| None,
                    &Default::default(),
                );
                let Some(Tag::List(list)) = tag.get("attributes") else {
                    panic!("no attributes list for {}", case.name);
                };
                for entry in list {
                    let Some(Tag::String(name)) = entry.get("id") else {
                        panic!("attribute entry missing id for {}", case.name);
                    };
                    let Some(Tag::Double(base_bits)) = entry.get("base") else {
                        panic!("attribute entry missing double base for {}", case.name);
                    };
                    out.push((name.to_string().unwrap(), *base_bits));
                }
            },
        );
        assert!(ran, "vanilla data is missing");
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Saved `attributes` against the vanilla 26.3 witness `tools/test_mob_oxygen_bonus_parity.py` records (#2679).
    #[test]
    #[ignore = "run by tools/test_mob_oxygen_bonus_parity.py"]
    fn a_mob_losing_air_under_water_saves_oxygen_bonus() {
        let path = std::env::var_os("SUNRISE_MOB_OXYGEN_BONUS_WITNESS").unwrap_or_else(|| {
            panic!(
                "SUNRISE_MOB_OXYGEN_BONUS_WITNESS is unset; run tools/test_mob_oxygen_bonus_parity.py, which records the witness"
            )
        });
        let raw = std::fs::read_to_string(&path).unwrap_or_else(|err| {
            panic!(
                "failed to read SUNRISE_MOB_OXYGEN_BONUS_WITNESS ({}): {err}; run tools/test_mob_oxygen_bonus_parity.py",
                std::path::Path::new(&path).display()
            )
        });
        let witness: Witness = serde_json::from_str(&raw).unwrap();
        assert_eq!(witness.minecraft, "26.3");
        assert!(!witness.cases.is_empty());
        for case in &witness.cases {
            let expected: Vec<(String, u64)> = case
                .attributes
                .iter()
                .map(|row| {
                    (
                        row.id.clone(),
                        u64::from_str_radix(&row.base_bits, 16).unwrap(),
                    )
                })
                .collect();
            assert_eq!(saved_attributes(case), expected, "{}", case.name);
        }
    }
}
#[cfg(test)]
mod poison_effect_tests {
    use super::*;
    use crate::mobs::MobTypes;
    use std::sync::Arc;

    #[test]
    fn poison_effect_damages_living_mobs_but_not_undead() {
        let mut test_level = crate::health::TestLevel::new(0);
        let level = &mut test_level.level();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.local/sunrise-client")
            .join(sunrise_core::VANILLA_VERSION);
        if !root.join("entity-types.json").exists() {
            return;
        }
        let data = MobTypes::load(&root).unwrap();

        // Pig is not undead: should take damage from poison.
        let pig_kind = Arc::new(data.types.get("minecraft:pig").unwrap().clone());
        let mut pig = Mob::new(1, pig_kind, Vec3::new(0.0, 4.0, 0.0), 0.0);
        pig.add_effect("poison", 100, 0);
        assert_eq!(pig.extra.effects[0].id, "minecraft:poison");
        let initial_pig_health = pig.health;
        tick_effects(
            &mut pig,
            crate::test_resources::server_loop_context(),
            level,
            None,
        );
        assert_eq!(
            pig.health,
            initial_pig_health - 1.0,
            "living mob should take 1.0 damage from poison"
        );

        // Zombie is undead: immune to poison damage.
        let zombie_kind = Arc::new(data.types.get("minecraft:zombie").unwrap().clone());
        let mut zombie = Mob::new(2, zombie_kind, Vec3::new(0.0, 4.0, 0.0), 0.0);
        zombie.add_effect("poison", 100, 0);
        let initial_zombie_health = zombie.health;
        tick_effects(
            &mut zombie,
            crate::test_resources::server_loop_context(),
            level,
            None,
        );
        assert_eq!(
            zombie.health, initial_zombie_health,
            "undead mobs are immune to poison"
        );
    }

    /// `LivingEntity.addEffect` runs `AbsorptionMobEffect.onEffectStarted` for
    /// every effect it accepts: the same Absorption given again refills the
    /// shield, and a weaker one still tops it up to its own level (#11386).
    #[test]
    fn absorption_refills_on_every_accepted_add() {
        use std::sync::Arc;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.local/sunrise-client")
            .join(sunrise_core::VANILLA_VERSION);
        if !root.join("entity-types.json").exists() {
            return;
        }
        let data = MobTypes::load(&root).unwrap();
        let kind = Arc::new(data.types.get("minecraft:cow").unwrap().clone());
        let mut cow = Mob::new(1, kind, Vec3::new(0.0, 4.0, 0.0), 0.0);
        cow.add_effect("absorption", 600, 0);
        assert_eq!(cow.absorption, 4.0);
        // A hit used it up.
        cow.absorption = 0.0;
        cow.add_effect("absorption", 600, 0);
        assert_eq!(cow.absorption, 4.0, "the same effect again refills it");
        cow.add_effect("absorption", 600, 2);
        assert_eq!(cow.absorption, 12.0);
        cow.absorption = 2.0;
        cow.add_effect("absorption", 600, 0);
        assert_eq!(cow.absorption, 4.0, "a weaker one tops it up to its level");
    }

    /// Instant health and harm given at amplifier 32 shift by 0, as Java's
    /// `<<` does (#11386).
    #[test]
    fn instant_effects_shift_like_java_on_mobs() {
        use std::sync::Arc;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.local/sunrise-client")
            .join(sunrise_core::VANILLA_VERSION);
        if !root.join("entity-types.json").exists() {
            return;
        }
        let data = MobTypes::load(&root).unwrap();
        let kind = Arc::new(data.types.get("minecraft:iron_golem").unwrap().clone());
        let mut golem = Mob::new(1, kind, Vec3::new(0.0, 4.0, 0.0), 0.0);
        golem.attrs.max_health = 100.0;
        golem.health = 60.0;
        golem.add_effect("instant_health", 6, 32);
        tick_effects(
            &mut golem,
            crate::test_resources::server_loop_context(),
            &mut crate::health::TestLevel::new(0).level(),
            None,
        );
        assert_eq!(golem.health, 64.0);
    }

    /// A mob's effects act on it: instant health and harm (inverted for the
    /// undead), Resistance taking 20% a level off a hit, Absorption soaking
    /// damage before health, Slow Falling capping gravity while it falls.
    #[test]
    fn mob_effects_heal_harm_resist_absorb_and_slow_the_fall() {
        let mut test_level = crate::health::TestLevel::new(0);
        let level = &mut test_level.level();
        use std::sync::Arc;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.local/sunrise-client")
            .join(sunrise_core::VANILLA_VERSION);
        if !root.join("entity-types.json").exists() {
            return;
        }
        let data = MobTypes::load(&root).unwrap();
        let make = |name: &str| {
            let kind = Arc::new(data.types.get(name).unwrap().clone());
            let mut m = Mob::new(1, kind, Vec3::new(0.0, 4.0, 0.0), 0.0);
            m.attrs.max_health = 100.0;
            m.health = 60.0;
            m
        };
        // instant_health 1 heals 8 a tick, instant_damage 0 hurts 6 once (hit frames).
        let mut golem = make("minecraft:iron_golem");
        golem.add_effect("instant_health", 6, 1);
        tick_effects(
            &mut golem,
            crate::test_resources::server_loop_context(),
            level,
            None,
        );
        assert_eq!(golem.health, 68.0);
        let mut golem = make("minecraft:iron_golem");
        golem.add_effect("instant_damage", 6, 0);
        tick_effects(
            &mut golem,
            crate::test_resources::server_loop_context(),
            level,
            None,
        );
        assert_eq!(golem.health, 54.0);
        // The undead are healed by harm.
        let mut zombie = make("minecraft:zombie");
        zombie.add_effect("instant_damage", 6, 0);
        tick_effects(
            &mut zombie,
            crate::test_resources::server_loop_context(),
            level,
            None,
        );
        assert_eq!(zombie.health, 64.0);
        // Resistance V (amplifier 4) takes it all, III takes 80%.
        let mut golem = make("minecraft:iron_golem");
        golem.health = 100.0;
        golem.add_effect("resistance", 100, 4);
        golem.damage(level, 5.0, Damage::of(DamageKind::Generic));
        assert_eq!(golem.health, 100.0);
        let mut golem = make("minecraft:iron_golem");
        golem.health = 100.0;
        golem.add_effect("resistance", 100, 2);
        golem.damage(level, 10.0, Damage::of(DamageKind::Generic));
        assert_eq!(golem.health, 96.0);
        // Absorption II: 8 hearts-halves, 5 damage leaves 3 and costs no health.
        let mut golem = make("minecraft:iron_golem");
        golem.health = 100.0;
        golem.add_effect("absorption", 100, 1);
        assert_eq!(golem.absorption, 8.0);
        golem.damage(level, 5.0, Damage::of(DamageKind::Generic));
        assert_eq!((golem.health, golem.absorption), (100.0, 3.0));
        // Slow Falling: gravity floors at 0.01 while falling, not while rising.
        let mut pig = make("minecraft:pig");
        let full = pig.effective_gravity();
        pig.add_effect("slow_falling", 100, 0);
        assert!(full > 0.01);
        assert_eq!(pig.effective_gravity(), 0.01);
        pig.core.velocity.y = 0.5;
        assert_eq!(pig.effective_gravity(), full);
    }

    #[test]
    fn invisibility_flag_updates_only_when_effects_change() {
        let mut test_level = crate::health::TestLevel::new(0);
        let level = &mut test_level.level();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.local/sunrise-client")
            .join(sunrise_core::VANILLA_VERSION);
        if !root.join("entity-types.json").exists() {
            return;
        }
        let data = MobTypes::load(&root).unwrap();
        let kind = Arc::new(data.types.get("minecraft:pig").unwrap().clone());
        let mut pig = Mob::new(1, kind, Vec3::new(0.0, 4.0, 0.0), 0.0);
        pig.add_effect("invisibility", 4, 0);
        tick_effects(
            &mut pig,
            crate::test_resources::server_loop_context(),
            level,
            None,
        );
        assert!(pig.is_invisible());
        pig.invisible = false;
        tick_effects(
            &mut pig,
            crate::test_resources::server_loop_context(),
            level,
            None,
        );
        assert!(!pig.is_invisible());
        pig.add_effect("speed", 10, 0);
        tick_effects(
            &mut pig,
            crate::test_resources::server_loop_context(),
            level,
            None,
        );
        assert!(pig.is_invisible());
        tick_effects(
            &mut pig,
            crate::test_resources::server_loop_context(),
            level,
            None,
        );
        assert!(!pig.is_invisible());
    }

    #[test]
    fn effect_refresh_every_600_ticks_resets_manual_visibility() {
        let mut test_level = crate::health::TestLevel::new(0);
        let level = &mut test_level.level();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.local/sunrise-client")
            .join(sunrise_core::VANILLA_VERSION);
        if !root.join("entity-types.json").exists() {
            return;
        }
        let data = MobTypes::load(&root).unwrap();
        let kind = Arc::new(data.types.get("minecraft:pig").unwrap().clone());
        let mut pig = Mob::new(1, kind, Vec3::new(0.0, 4.0, 0.0), 0.0);
        pig.add_effect("speed", 602, 0);
        tick_effects(
            &mut pig,
            crate::test_resources::server_loop_context(),
            level,
            None,
        );
        assert!(!pig.is_invisible());
        pig.invisible = true;
        tick_effects(
            &mut pig,
            crate::test_resources::server_loop_context(),
            level,
            None,
        );
        assert_eq!(pig.extra.effects[0].duration, 600);
        assert!(
            !pig.is_invisible(),
            "LivingEntity's periodic effect update clears the manual flag at duration 600"
        );
    }

    /// `LivingEntity.tickEffects` ticks each effect with the mob's list in
    /// place: a Poison hit reads Resistance there (0.8 of 1.0 at level I).
    #[test]
    fn effect_ticks_find_the_other_effects() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.local/sunrise-client")
            .join(sunrise_core::VANILLA_VERSION);
        if !root.join("entity-types.json").exists() {
            return;
        }
        // A pig always holds a sound variant, so a hurt pig always makes its
        // sound and draws the voice pitch before `onMobHurt` rolls Infested.
        let tables = crate::mobs::variants::VariantTables::load_prepared(&root);
        let mut test_level = crate::health::TestLevel::new(0);
        let level = &mut test_level.level().with_variants(&tables);
        let data = MobTypes::load(&root).unwrap();
        let pig_kind = Arc::new(data.types.get("minecraft:pig").unwrap().clone());
        let mut pig = Mob::new(1, pig_kind.clone(), Vec3::new(0.0, 4.0, 0.0), 0.0);
        pig.health = 20.0;
        pig.extra
            .effects
            .push(crate::mobs::StoredEffect::new("minecraft:poison", 25, 0));
        pig.extra.effects.push(crate::mobs::StoredEffect::new(
            "minecraft:resistance",
            -1,
            0,
        ));
        tick_effects(
            &mut pig,
            crate::test_resources::server_loop_context(),
            level,
            None,
        );
        assert_eq!(pig.health, 19.2);
        // `onMobHurt` finds Infested in the same in-place list: the hurt mob
        // leaves a silverfish call in the outbox.
        let spawned = (0..100).any(|seed| {
            let mut pig = Mob::new(2, pig_kind.clone(), Vec3::new(0.0, 4.0, 0.0), 0.0);
            pig.random = sunrise_core::random::LegacyRandom::new(seed);
            pig.extra
                .effects
                .push(crate::mobs::StoredEffect::new("minecraft:poison", 25, 0));
            pig.extra
                .effects
                .push(crate::mobs::StoredEffect::new("minecraft:infested", -1, 0));
            tick_effects(
                &mut pig,
                crate::test_resources::server_loop_context(),
                level,
                None,
            );
            pig.outbox
                .iter()
                .any(|e| matches!(e, MobEvent::Infested { .. }))
        });
        assert!(spawned, "a hurt while infested pushes Infested");
    }

    /// `MobEffectInstance.hasRemainingDuration` is false at 0 ticks, so an effect
    /// loaded with `duration: 0` is over on its first tick instead of counting
    /// down to -1, the value that means infinite.
    #[test]
    fn a_zero_duration_effect_is_dropped_not_made_infinite() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.local/sunrise-client")
            .join(sunrise_core::VANILLA_VERSION);
        if !root.join("entity-types.json").exists() {
            return;
        }
        let data = MobTypes::load(&root).unwrap();
        let pig_kind = Arc::new(data.types.get("minecraft:pig").unwrap().clone());
        let mut pig = Mob::new(1, pig_kind, Vec3::new(0.0, 4.0, 0.0), 0.0);
        pig.health = 20.0;
        pig.extra
            .effects
            .push(crate::mobs::StoredEffect::new("minecraft:poison", 0, 0));
        let mut test_level = crate::health::TestLevel::new(0);
        tick_effects(
            &mut pig,
            crate::test_resources::server_loop_context(),
            &mut test_level.level(),
            None,
        );
        assert!(pig.extra.effects.is_empty());
        // A poison with no remaining duration does not get its first tick either.
        assert_eq!(pig.health, 20.0);
    }

    /// `checkTotemDeathProtection` inside a tick's damage adds the totem's
    /// effects to the live list: they stay on the mob after the tick.
    #[test]
    fn a_totem_fired_by_effect_damage_keeps_its_effects() {
        let mut test_level = crate::health::TestLevel::new(0);
        let level = &mut test_level.level();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.local/sunrise-client")
            .join(sunrise_core::VANILLA_VERSION);
        if !root.join("entity-types.json").exists() {
            return;
        }
        let data = MobTypes::load(&root).unwrap();
        let pig_kind = Arc::new(data.types.get("minecraft:pig").unwrap().clone());
        let mut pig = Mob::new(1, pig_kind, Vec3::new(0.0, 4.0, 0.0), 0.0);
        pig.extra
            .set_main_hand_stack(Some(crate::mobs::totem_tests::totem_with_components()));
        pig.extra.effects.push(crate::mobs::StoredEffect::new(
            "minecraft:instant_damage",
            5,
            4,
        ));
        tick_effects(
            &mut pig,
            crate::test_resources::server_loop_context(),
            level,
            None,
        );
        assert_eq!(pig.health, 1.0);
        for effect in [
            "minecraft:regeneration",
            "minecraft:absorption",
            "minecraft:fire_resistance",
        ] {
            assert!(
                pig.extra
                    .effects
                    .iter()
                    .any(|e| e.id == effect && e.duration > 0),
                "{effect} kept after the totem fired"
            );
        }
    }

    /// `WitherMobEffect.applyEffectTick` hurts with `wither`, not `magic`:
    /// the damage the tick deals keeps its kind.
    #[test]
    fn the_wither_effect_hurts_with_wither() {
        let mut test_level = crate::health::TestLevel::new(0);
        let level = &mut test_level.level();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.local/sunrise-client")
            .join(sunrise_core::VANILLA_VERSION);
        if !root.join("entity-types.json").exists() {
            return;
        }
        let data = MobTypes::load(&root).unwrap();
        let pig_kind = Arc::new(data.types.get("minecraft:pig").unwrap().clone());
        let mut pig = Mob::new(1, pig_kind, Vec3::new(0.0, 4.0, 0.0), 0.0);
        pig.extra
            .effects
            .push(crate::mobs::StoredEffect::new("minecraft:wither", 40, 0));
        tick_effects(
            &mut pig,
            crate::test_resources::server_loop_context(),
            level,
            None,
        );
        assert_eq!(
            pig.last_damage.map(|(d, _)| d.kind),
            Some(DamageKind::Wither)
        );
    }
}
#[cfg(test)]
mod powder_snow_particle_tests {
    use super::*;

    /// A ridden mount uses the controlling player's known movement for the
    /// powder-snow roll, even when the mount's own delta is zero.
    #[test]
    #[ignore = "daily"]
    fn a_controlled_mount_uses_its_riders_known_movement() {
        let seed = (0..1000)
            .find(|seed| {
                let mut random = sunrise_core::random::LegacyRandom::new(*seed);
                random.next_boolean()
            })
            .unwrap();
        let player_movement = Vec3::new(0.2, 0.0, 0.0);
        let mut expected_random = sunrise_core::random::LegacyRandom::new(seed);
        let expected =
            powder_snow_particle_velocity(player_movement, &mut expected_random).unwrap();

        let ran = crate::mobs::world::with_built_test_world(
            &[],
            |world, registry| {
                for cx in -1..1 {
                    for cz in -1..1 {
                        world.chunks.insert(
                            (cx, cz),
                            std::sync::Arc::new(crate::chunk::Chunk::empty(cx, cz)),
                        );
                    }
                }
                world
                    .set(
                        0,
                        64,
                        0,
                        registry.default_state("minecraft:powder_snow").unwrap(),
                    )
                    .unwrap();
            },
            |w, types| {
                let mut w = w.clone();
                w.controlling_player_movement = Some(player_movement);
                let kind = std::sync::Arc::new(types.types["minecraft:horse"].clone());
                let mut horse = Mob::new(1, kind, Vec3::new(0.5, 64.0, 0.5), 0.0);
                horse.extra.set_saddled(true);
                horse.rider = Some(crate::mobs::equine::Rider::default());
                let mut level = crate::health::TestLevel::new(seed);
                let mut events = Vec::new();

                effects_from_blocks(&mut horse, &w, &mut level.level(), &mut events);

                assert!(events.iter().any(|event| matches!(
                    event,
                    MobEvent::PowderSnowParticle { velocity, .. } if *velocity == expected
                )));
            },
        );
        assert!(ran, "the vanilla test resources must be available");
    }
}
#[cfg(test)]
mod ravager_noai_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    #[ignore = "daily"]
    fn ravager_counters_tick_without_ai_and_stun_starts_a_full_roar() {
        crate::mobs::world::with_test_world(&[], |w, types| {
            for no_ai in [false, true] {
                for initial in [(20, 30, 5), (0, 0, 0), (-2, -3, -4), (2, 2, 0)] {
                    let kind = Arc::new(types.types["minecraft:ravager"].clone());
                    let mut mob = Mob::new(1, kind, Vec3::new(10.5, 200.0, 10.5), 0.0);
                    mob.no_ai = no_ai;
                    mob.no_gravity = true;
                    mob.persistent = true;
                    mob.extra.counter = initial.0;
                    mob.extra.counter2 = initial.1;
                    mob.extra.anim_ticks = initial.2;
                    let mut test_level = crate::health::TestLevel::new(0);
                    let mut events = Vec::new();
                    for elapsed in 1..=22 {
                        tick(&mut mob, w, &mut test_level.level(), &mut events);
                        let attack = if initial.0 > 0 {
                            (initial.0 - elapsed).max(0)
                        } else {
                            initial.0
                        };
                        let stun = if initial.1 > 0 {
                            (initial.1 - elapsed).max(0)
                        } else {
                            initial.1
                        };
                        let roar = match initial {
                            (20, 30, 5) => (5 - elapsed).max(0),
                            (2, 2, 0) if elapsed >= 2 => (22 - elapsed).max(0),
                            _ => initial.2,
                        };
                        assert_eq!(
                            (mob.extra.counter, mob.extra.counter2, mob.extra.anim_ticks),
                            (attack, stun, roar),
                            "NoAI={no_ai}, initial={initial:?}, tick={elapsed}"
                        );
                    }
                }
            }
        });
    }
}
#[cfg(test)]
mod ridden_tests {
    use super::*;
    use crate::mobs::world::with_test_world;

    /// #2920: a saddled horse ridden forward, ticked on the server; with
    /// `client` its rider's client moves it (`travelRidden` without
    /// `canSimulateMovement`): it only turns to the rider's look and stops.
    fn ridden(client: bool) -> Option<Mob> {
        let mut out = None;
        with_test_world(&[], |w, types| {
            let kind = std::sync::Arc::new(types.types["minecraft:horse"].clone());
            let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.0, 0.5), 0.0);
            m.set_saddle(Some(crate::items::ItemStack::new("minecraft:saddle", 1)));
            m.persistent = true;
            m.rider = Some(super::super::equine::Rider {
                forward: 1.0,
                yaw: 90.0,
                client,
                ..Default::default()
            });
            let (mut test_level, mut events) = (crate::health::TestLevel::new(0), Vec::new());
            let level = &mut test_level.level();
            for _ in 0..5 {
                tick(&mut m, w, level, &mut events);
            }
            out = Some(m);
        });
        out
    }

    #[test]
    #[ignore = "daily"]
    fn the_server_leaves_a_horse_to_its_riders_client() {
        let Some(moved) = ridden(false) else {
            return;
        };
        // The host's own ride: the horse walks west and falls through the air.
        assert!(moved.core.position.x < 0.4, "{:?}", moved.core.position);
        assert!(moved.core.position.y < 64.0, "{:?}", moved.core.position);
        let held = ridden(true).unwrap();
        assert_eq!(held.core.position, Vec3::new(0.5, 64.0, 0.5));
        assert_eq!(held.core.velocity, Vec3::ZERO);
        assert_eq!(held.yaw, 90.0, "tickRidden still turns it");
    }
}
#[cfg(test)]
mod same_vehicle_push_tests {
    use super::*;
    use crate::mobs::world::with_test_world;

    #[test]
    #[ignore = "daily"]
    fn zombie_horse_sunburn_checks_body_not_head() {
        assert!(with_test_world(&[], |world, types| {
            let mut world = world.clone();
            world.monsters_burn = true;
            let mut horse = Mob::new(
                1,
                std::sync::Arc::new(types.types["minecraft:zombie_horse"].clone()),
                Vec3::ZERO,
                0.0,
            );
            horse.extra.set_slot_id(
                sunrise_items::equipment::HEAD,
                Some("minecraft:iron_helmet".into()),
            );
            let mut events = Vec::new();
            for _ in 0..1000 {
                burn_undead(&mut horse, &world, &mut events);
            }
            assert!(horse.fire_ticks > 0);
            assert!(events.is_empty());
            horse.fire_ticks = 0;
            horse
                .extra
                .set_body(Some("minecraft:leather_horse_armor".into()));
            for _ in 0..1000 {
                burn_undead(&mut horse, &world, &mut events);
            }
            assert_eq!(horse.fire_ticks, 0);
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, MobEvent::SunProtectionWear { .. }))
            );
        }));
    }

    #[test]
    #[ignore = "daily"]
    fn leather_body_armor_prevents_freezing() {
        assert!(with_test_world(&[], |w, types| {
            let mut horse = Mob::new(
                1,
                std::sync::Arc::new(types.types["minecraft:horse"].clone()),
                Vec3::ZERO,
                0.0,
            );
            assert!(can_freeze(&horse, w));
            horse
                .extra
                .set_body(Some("minecraft:leather_horse_armor".into()));
            assert!(!can_freeze(&horse, w));
            horse
                .extra
                .set_body(Some("minecraft:iron_horse_armor".into()));
            assert!(can_freeze(&horse, w));
        }));
    }

    /// What a mob holds and wears, by `EquipmentSlot`: the hand's item, the
    /// worn armour's stack (a dyed piece keeps its colour), a horse's
    /// armour in the body slot and its saddle, and nothing else.
    #[test]
    #[ignore = "daily"]
    fn a_mobs_equipment_is_listed_by_slot() {
        assert!(
            with_test_world(&[], |_, types| {
                let mob = |name: &str| {
                    Mob::new(
                        1,
                        std::sync::Arc::new(types.types[name].clone()),
                        Vec3::new(0.5, 64.0, 0.5),
                        0.0,
                    )
                };
                let mut zombie = mob("minecraft:zombie");
                assert!(zombie.equipment_stacks().iter().all(Option::is_none));
                zombie
                    .extra
                    .set_main_hand(Some(std::sync::Arc::from("minecraft:iron_sword")));
                zombie.extra.set_slot_id(
                    sunrise_items::equipment::FEET,
                    Some(std::sync::Arc::from("minecraft:iron_boots")),
                );
                let worn = zombie.equipment_stacks();
                assert_eq!(
                    worn[0].as_ref().unwrap().item.as_ref(),
                    "minecraft:iron_sword"
                );
                assert_eq!(
                    worn[2].as_ref().unwrap().item.as_ref(),
                    "minecraft:iron_boots"
                );
                assert_eq!(worn.iter().flatten().count(), 2);
                let mut horse = mob("minecraft:horse");
                horse
                    .extra
                    .set_body(Some(std::sync::Arc::from("minecraft:iron_horse_armor")));
                horse.set_saddle(Some(crate::items::ItemStack::new("minecraft:saddle", 1)));
                let gear = horse.equipment_stacks();
                assert_eq!(
                    gear[6].as_ref().unwrap().item.as_ref(),
                    "minecraft:iron_horse_armor"
                );
                assert_eq!(gear[7].as_ref().unwrap().item.as_ref(), "minecraft:saddle");
                assert!(gear[5].is_none());
            }),
            "vanilla data is missing"
        );
    }

    /// `Entity.push(Entity)` returns at once for `isPassengerOfSameVehicle`
    /// (the same `getRootVehicle`): a camel and the husk on its back, seated
    /// half a block toward its front and so inside its box, never push each
    /// other (#3199). The camel still pushes a mob that only overlaps it.
    #[test]
    #[ignore = "daily"]
    fn a_camel_and_its_rider_never_push_each_other() {
        let mut test_level = crate::health::TestLevel::new(0);
        let level = &mut test_level.level();
        // The mobs the camel pushes, and its velocity after, with these mobs
        // around: a husk on its back, and a zombie standing in its back half.
        let mut push = |zombie_too: bool| {
            let mut out = None;
            let mut riders = Vec::new();
            assert!(
                with_test_world(&[], |_, types| {
                    let mob = |id: u32, name: &str, at: Vec3| {
                        Mob::new(id, std::sync::Arc::new(types.types[name].clone()), at, 0.0)
                    };
                    let mut camel = mob(1, "minecraft:camel", Vec3::new(0.5, 64.0, 0.5));
                    let mut husk = mob(2, "minecraft:husk", Vec3::new(0.5, 65.5, 1.0));
                    camel.extra.rider = Some(husk.core.id);
                    husk.extra.mount = Some(camel.core.id);
                    riders.push(husk.seen(None, &crate::items::Items::empty()));
                    if zombie_too {
                        riders.push(
                            mob(3, "minecraft:zombie", Vec3::new(0.5, 64.0, 0.0))
                                .seen(None, &crate::items::Items::empty()),
                        );
                    }
                    out = Some(camel);
                }),
                "vanilla data is missing"
            );
            let mut camel = out?;
            let mut events = Vec::new();
            assert!(
                with_test_world(&riders, |w, _| {
                    push_entities(&mut camel, w, level, &mut events)
                }),
                "vanilla data is missing"
            );
            let pushed: Vec<u32> = events
                .iter()
                .filter_map(|e| match e {
                    MobEvent::Push {
                        target: Who::Mob(id),
                        ..
                    } => Some(*id),
                    _ => None,
                })
                .collect();
            Some((pushed, camel.core.velocity))
        };
        let Some((pushed, velocity)) = push(false) else {
            return;
        };
        assert_eq!(pushed, Vec::<u32>::new(), "the camel pushes its own rider");
        assert_eq!(velocity, Vec3::ZERO, "its rider pushes the camel");
        let (pushed, _) = push(true).unwrap();
        assert_eq!(pushed, vec![3], "the camel pushes the zombie");
    }

    #[test]
    #[ignore = "daily"]
    fn sleeping_villager_vetoes_only_pushes_received_during_other_mobs_ticks() {
        let mut pair = None;
        let ran = with_test_world(&[], |_, types| {
            let make = |id, name: &str, x| {
                Mob::new(
                    id,
                    std::sync::Arc::new(types.types[name].clone()),
                    Vec3::new(x, 64.0, 0.5),
                    0.0,
                )
            };
            let mut villager = make(1, "minecraft:villager", 0.5);
            villager.extra.ints[1] = 1;
            pair = Some((villager, make(2, "minecraft:cow", 0.9)));
        });
        // Without the vanilla data under .local/sunrise-client the world
        // cannot be built: the test has nothing to check.
        assert!(ran, "vanilla data is missing");
        let Some((mut villager, mut cow)) = pair else {
            return;
        };
        let mut events = Vec::new();
        let ran = with_test_world(
            &[villager.seen(None, &crate::items::Items::empty())],
            |w, _| {
                push_entities(
                    &mut cow,
                    w,
                    &mut crate::health::TestLevel::new(0).level(),
                    &mut events,
                );
            },
        );
        // Without the vanilla data under .local/sunrise-client the world
        // cannot be built: the test has nothing to check.
        assert!(ran, "vanilla data is missing");
        assert!(events.is_empty());
        assert_eq!(cow.core.velocity, Vec3::ZERO);

        let ran = with_test_world(&[cow.seen(None, &crate::items::Items::empty())], |w, _| {
            push_entities(
                &mut villager,
                w,
                &mut crate::health::TestLevel::new(0).level(),
                &mut events,
            );
        });
        // Without the vanilla data under .local/sunrise-client the world
        // cannot be built: the test has nothing to check.
        assert!(ran, "vanilla data is missing");
        assert!(events.iter().any(|e| matches!(
            e,
            MobEvent::Push {
                target: Who::Mob(2),
                ..
            }
        )));
        assert!(villager.core.velocity.x < 0.0);
    }

    #[test]
    #[ignore = "daily"]
    fn sleeping_fox_vetoes_pushes_received_during_other_mobs_ticks() {
        let mut pair = None;
        let ran = with_test_world(&[], |_, types| {
            let make = |id, name: &str, x| {
                Mob::new(
                    id,
                    std::sync::Arc::new(types.types[name].clone()),
                    Vec3::new(x, 64.0, 0.5),
                    0.0,
                )
            };
            let mut fox = make(1, "minecraft:fox", 0.5);
            fox.extra.ints[0] |= super::super::fox::SLEEPING;
            pair = Some((fox, make(2, "minecraft:cow", 0.9)));
        });
        // Without the vanilla data under .local/sunrise-client the world
        // cannot be built: the test has nothing to check.
        assert!(ran, "vanilla data is missing");
        let Some((mut fox, mut cow)) = pair else {
            return;
        };
        let mut events = Vec::new();
        let ran = with_test_world(&[fox.seen(None, &crate::items::Items::empty())], |w, _| {
            push_entities(
                &mut cow,
                w,
                &mut crate::health::TestLevel::new(0).level(),
                &mut events,
            );
        });
        // Without the vanilla data under .local/sunrise-client the world
        // cannot be built: the test has nothing to check.
        assert!(ran, "vanilla data is missing");
        assert!(events.is_empty());
        assert_eq!(cow.core.velocity, Vec3::ZERO);

        fox.extra.ints[0] &= !super::super::fox::SLEEPING;
        let ran = with_test_world(&[fox.seen(None, &crate::items::Items::empty())], |w, _| {
            push_entities(
                &mut cow,
                w,
                &mut crate::health::TestLevel::new(0).level(),
                &mut events,
            );
        });
        // Without the vanilla data under .local/sunrise-client the world
        // cannot be built: the test has nothing to check.
        assert!(ran, "vanilla data is missing");
        assert!(events.iter().any(|e| matches!(
            e,
            MobEvent::Push {
                target: Who::Mob(1),
                ..
            }
        )));
    }

    #[test]
    #[ignore = "daily"]
    fn a_ridden_horse_is_not_pushed_but_still_pushes() {
        let mut test_level = crate::health::TestLevel::new(0);
        let level = &mut test_level.level();
        let pair = |ridden: bool| {
            let mut out = None;
            assert!(
                with_test_world(&[], |_, types| {
                    let mob = |id: u32, name: &str, at: Vec3| {
                        Mob::new(id, std::sync::Arc::new(types.types[name].clone()), at, 0.0)
                    };
                    let mut horse = mob(1, "minecraft:horse", Vec3::new(0.5, 64.0, 0.5));
                    if ridden {
                        horse.extra.rider = Some(3);
                    }
                    let cow = mob(2, "minecraft:cow", Vec3::new(1.4, 64.0, 0.5));
                    out = Some((horse, cow));
                }),
                "vanilla data is missing"
            );
            out
        };
        let pushed = |events: &[MobEvent]| -> Vec<u32> {
            events
                .iter()
                .filter_map(|e| match e {
                    MobEvent::Push {
                        target: Who::Mob(id),
                        ..
                    } => Some(*id),
                    _ => None,
                })
                .collect()
        };
        let Some((mut horse, cow)) = pair(true) else {
            return;
        };
        let mut events = Vec::new();
        assert!(
            with_test_world(&[cow.seen(None, &crate::items::Items::empty())], |w, _| {
                push_entities(&mut horse, w, level, &mut events)
            }),
            "vanilla data is missing"
        );
        assert_eq!(pushed(&events), vec![2], "the ridden horse pushes the cow");
        assert_eq!(
            horse.core.velocity,
            Vec3::ZERO,
            "the cow pushes the ridden horse"
        );

        let (horse, mut cow) = pair(true).unwrap();
        let mut events = Vec::new();
        assert!(
            with_test_world(
                &[horse.seen(None, &crate::items::Items::empty())],
                |w, _| push_entities(&mut cow, w, level, &mut events),
            ),
            "vanilla data is missing"
        );
        assert_eq!(
            pushed(&events),
            Vec::<u32>::new(),
            "the cow pushes the ridden horse"
        );
        assert_eq!(
            cow.core.velocity,
            Vec3::ZERO,
            "a ridden horse is not pushable"
        );

        let (horse, mut cow) = pair(false).unwrap();
        let mut events = Vec::new();
        assert!(
            with_test_world(
                &[horse.seen(None, &crate::items::Items::empty())],
                |w, _| push_entities(&mut cow, w, level, &mut events),
            ),
            "vanilla data is missing"
        );
        assert_eq!(
            pushed(&events),
            vec![1],
            "the cow pushes a horse nobody rides"
        );
    }
}
#[cfg(test)]
mod selector_restore_tests {
    use super::super::goals::Goal;
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[derive(Debug)]
    struct TrackedGoal {
        progress: i32,
        drops: Arc<AtomicUsize>,
    }
    impl Drop for TrackedGoal {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }
    impl Goal for TrackedGoal {
        #[inline]
        fn flags(&self) -> u8 {
            0
        }
        #[inline]
        fn can_use(&mut self, _: &mut Mob, _: &mut Cx) -> bool {
            false
        }
        #[inline]
        fn box_clone(&self) -> Box<dyn Goal> {
            panic!("selectors must not clone goals")
        }
        #[inline]
        fn set_start_delay(&mut self, ticks: i32) {
            self.progress = ticks;
        }
        #[inline]
        fn name(&self) -> &'static str {
            if self.progress == 7 {
                "progress"
            } else {
                "initial"
            }
        }
    }

    // Exercise the production acquisition site, not just the restoration helper.
    // This is an engine Goal callback, not native Game integration coverage.
    #[test]
    #[ignore = "daily"]
    fn server_ai_step_restores_live_selectors_after_goal_unwind() {
        use crate::mobs::world::with_resource_test_world;
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::sync::{Mutex, atomic::AtomicBool};
        #[derive(Debug)]
        struct Probe {
            calls: Arc<Mutex<Vec<(usize, u32)>>>,
            panic: Arc<AtomicBool>,
            ticks: u32,
        }
        impl Goal for Probe {
            #[inline]
            fn flags(&self) -> u8 {
                0
            }
            #[inline]
            fn can_use(&mut self, _: &mut Mob, _: &mut Cx) -> bool {
                true
            }
            #[inline]
            fn every_tick(&self) -> bool {
                true
            }
            #[inline]
            fn box_clone(&self) -> Box<dyn Goal> {
                panic!("live goals must not clone")
            }
            #[inline]
            fn tick(&mut self, _: &mut Mob, _: &mut Cx) {
                self.ticks += 1;
                self.calls
                    .lock()
                    .unwrap()
                    .push((self as *const Self as usize, self.ticks));
                if self.panic.load(Ordering::SeqCst) {
                    std::panic::resume_unwind(Box::new(73_u32));
                }
            }
        }
        let root = std::path::PathBuf::from(
            std::env::var_os("SUNRISE_TEST_RESOURCES").expect("set SUNRISE_TEST_RESOURCES"),
        );
        assert!(
            with_resource_test_world(
                &root,
                &[],
                true,
                true,
                |_, _| {},
                |world, _| {
                    for panic_at in [None, Some(0), Some(1)] {
                        // Full selector tick and the alternate running-only production path.
                        for age in [0, 2] {
                            let kind = crate::mobs::sensor_scan_tests::kind();
                            let mut mob = Mob::new(1, kind, Vec3::ZERO, 0.0);
                            mob.age = 0;
                            mob.ai.targets.clear();
                            mob.ai.goals.clear();
                            let calls = [
                                Arc::new(Mutex::new(Vec::new())),
                                Arc::new(Mutex::new(Vec::new())),
                            ];
                            let panics = [
                                Arc::new(AtomicBool::new(false)),
                                Arc::new(AtomicBool::new(false)),
                            ];
                            let mut identities = [0; 2];
                            for (i, selector) in [&mut mob.ai.targets, &mut mob.ai.goals]
                                .into_iter()
                                .enumerate()
                            {
                                let goal = Box::new(Probe {
                                    calls: calls[i].clone(),
                                    panic: panics[i].clone(),
                                    ticks: 0,
                                });
                                identities[i] = &*goal as *const Probe as usize;
                                selector.add_boxed(1, goal);
                            }
                            let mut level = crate::health::TestLevel::new(0);
                            let mut events = Vec::new();
                            // Start both live goals before testing either production branch.
                            let _ = server_ai_step(
                                &mut mob,
                                world,
                                &mut level.level(),
                                &mut events,
                                false,
                            );
                            mob.age = age;
                            if let Some(i) = panic_at {
                                panics[i].store(true, Ordering::SeqCst);
                            }
                            let result = catch_unwind(AssertUnwindSafe(|| {
                                let _ = server_ai_step(
                                    &mut mob,
                                    world,
                                    &mut level.level(),
                                    &mut events,
                                    false,
                                );
                            }));
                            if panic_at.is_some() {
                                assert_eq!(*result.unwrap_err().downcast::<u32>().unwrap(), 73);
                            } else {
                                assert!(result.is_ok());
                            }
                            assert_eq!(
                                mob.ai.targets.entries().count(),
                                1,
                                "actual target selector lost"
                            );
                            assert_eq!(
                                mob.ai.goals.entries().count(),
                                1,
                                "actual action selector lost"
                            );
                            for panic in &panics {
                                panic.store(false, Ordering::SeqCst);
                            }
                            let _ = server_ai_step(
                                &mut mob,
                                world,
                                &mut level.level(),
                                &mut events,
                                false,
                            );
                            for i in 0..2 {
                                let expected_ticks =
                                    if panic_at == Some(0) && i == 1 { 2 } else { 3 };
                                let expected: Vec<_> = (1..=expected_ticks)
                                    .map(|tick| (identities[i], tick))
                                    .collect();
                                assert_eq!(
                                    *calls[i].lock().unwrap(),
                                    expected,
                                    "live goal identity/progress {i}"
                                );
                            }
                        }
                    }
                }
            ),
            "production-site proof requires prepared resources"
        );
    }

    // Lower-layer ownership test, not a native callback integration test.
    #[test]
    fn selector_ownership_survives_normal_return_and_unwind() {
        for unwind in [false, true] {
            let mut mob = Mob::new(1, crate::mobs::sensor_scan_tests::kind(), Vec3::ZERO, 0.0);
            mob.ai.targets.clear();
            mob.ai.goals.clear();
            let drops = Arc::new(AtomicUsize::new(0));
            for selector in [&mut mob.ai.targets, &mut mob.ai.goals] {
                selector.add(
                    1,
                    TrackedGoal {
                        progress: 0,
                        drops: drops.clone(),
                    },
                );
            }
            let payload = Arc::new(17);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut borrowed = BorrowedGoalSelectors::new(&mut mob);
                borrowed.targets.set_start_delay("initial", 7);
                borrowed.goals.set_start_delay("initial", 7);
                borrowed.targets.disabled = 3;
                borrowed.goals.disabled = 5;
                if unwind {
                    std::panic::resume_unwind(Box::new(payload.clone()));
                }
            }));
            if unwind {
                let caught = result.unwrap_err().downcast::<Arc<i32>>().unwrap();
                assert!(Arc::ptr_eq(&caught, &payload));
            } else {
                assert!(result.is_ok());
            }
            assert!(mob.ai.targets.has("progress"));
            assert!(mob.ai.goals.has("progress"));
            assert_eq!(mob.ai.targets.disabled, 3);
            assert_eq!(mob.ai.goals.disabled, 5);
            assert_eq!(drops.load(Ordering::SeqCst), 0);
            drop(mob);
            assert_eq!(drops.load(Ordering::SeqCst), 2);
        }
    }
}
#[cfg(test)]
mod server_ai_brain_tests {
    use super::super::piglin::{Activity, angry_at, set_angry_at};
    use super::*;
    use crate::mobs::world::{test_player, with_built_test_world, with_test_world};
    use std::sync::Arc;

    /// What `server_ai_step` alone leaves on a piglin whose target lies dead (its
    /// celebration ticks and spot, and its `ADMIRING_DISABLED` time to live) and on a brute
    /// (its `ANGRY_AT` time to live).
    fn brain_after_one_step(
        w: &MobWorld,
        types: &super::super::MobTypes,
    ) -> (i32, bool, Option<i32>, Option<i32>) {
        let mut world = w.clone();
        let mut player = test_player(Vec3::new(3.5, 64.0, 0.5));
        player.alive = false;
        world.player = Some(player);
        let mut level = crate::health::TestLevel::new(0);
        let mut events = Vec::new();
        let kind = |name: &str| Arc::new(types.types[name].clone());
        let mut piglin = Mob::new(1, kind("minecraft:piglin"), Vec3::new(0.5, 64.0, 0.5), 0.0);
        piglin.ai.target = Some(Who::Player);
        piglin.extra.piglin.admire_disabled.set(5);
        let _ = server_ai_step(&mut piglin, &world, &mut level.level(), &mut events, false);
        let mut brute = Mob::new(
            2,
            kind("minecraft:piglin_brute"),
            Vec3::new(0.5, 64.0, 2.5),
            0.0,
        );
        set_angry_at(&mut brute, 5);
        let _ = server_ai_step(&mut brute, &world, &mut level.level(), &mut events, false);
        (
            piglin.extra.scratch[1],
            piglin.extra.home.is_some(),
            piglin.extra.piglin.admire_disabled.left(),
            angry_at(&brute),
        )
    }

    /// `Piglin` and `PiglinBrute.customServerAiStep` run the brain inside `Mob.serverAiStep`:
    /// a killed target starts the piglin's celebration, its memories run down, and the
    /// brute's `ANGRY_AT` runs down, all within `server_ai_step`, so a mod's row that skips
    /// the step skips them too.
    #[test]
    #[ignore = "daily"]
    fn the_piglin_brain_runs_inside_server_ai_step() {
        let mut outcome = None;
        let ran = with_test_world(&[], |w, types| {
            outcome = Some(brain_after_one_step(w, types))
        });
        assert!(ran, "vanilla data is missing");
        let (celebration, spot, admire_disabled, anger) = outcome.unwrap();
        assert!(celebration > 0 && spot, "the celebration starts");
        assert_eq!((admire_disabled, anger), (Some(4), Some(4)));
    }

    /// A mob of `name` at `at`, one tick from converting (`timeInOverworld` at 300), its
    /// sensors due this tick (`timeToTick` 1), a repellent remembered that isn't there, an
    /// `ANGRY_AT` with 3 ticks left and, for a piglin, a seen item's `ADMIRING_ITEM` with 3
    /// ticks left and a held gold ingot whose `ADMIRING_ITEM` runs out this tick.
    fn about_to_convert(types: &super::super::MobTypes, name: &str) -> Mob {
        let mut m = Mob::new(
            1,
            Arc::new(types.types[name].clone()),
            Vec3::new(0.5, 64.0, 0.5),
            0.0,
        );
        m.extra.counter2 = 300;
        m.extra.piglin.sensor_wait = 1;
        m.extra.repellent = Some([7, 7, 7]);
        set_angry_at(&mut m, 3);
        if m.species() == Species::Piglin {
            m.extra.piglin.seen_admire.set(3);
            m.extra.set_slot_id(
                sunrise_items::equipment::OFFHAND,
                Some("minecraft:gold_ingot".into()),
            );
            m.extra.using_item = 1;
        }
        m
    }

    /// What one whole tick of `m` leaves: whether it converted or finished admiring, its
    /// zombification count, its sensors' wait and remembered repellent, its `ANGRY_AT`, its
    /// seen item's `ADMIRING_ITEM` and its held item's.
    #[derive(Debug, PartialEq)]
    struct After {
        converted: bool,
        finished_admiring: bool,
        conversion: i32,
        sensor_wait: i32,
        repellent: Option<[i32; 3]>,
        angry_at: Option<i32>,
        seen_admire: Option<i32>,
        held_admire: i32,
    }

    fn one_tick(w: &MobWorld, mut m: Mob) -> After {
        let mut level = crate::health::TestLevel::new(0);
        let mut events = Vec::new();
        tick(&mut m, w, &mut level.level(), &mut events);
        After {
            converted: events.iter().any(|e| matches!(e, MobEvent::Convert { .. })),
            finished_admiring: events
                .iter()
                .any(|e| matches!(e, MobEvent::FinishAdmiring { .. })),
            conversion: m.extra.counter2,
            sensor_wait: m.extra.piglin.sensor_wait,
            repellent: m.extra.repellent,
            angry_at: angry_at(&m),
            seen_admire: m.extra.piglin.seen_admire.left(),
            held_admire: m.extra.using_item,
        }
    }

    /// The copy a native row with a cancelling `HEAD` on `Mob.serverAiStep` builds: its
    /// helper (the `lower` fixture's `server_ai`, cancelling) returns `Break(value)`, and the
    /// copy returns `value` before the body.
    fn cancelling_row(
        m: &mut Mob,
        _: &MobWorld<'_>,
        _: &mut DamageLevel<'_>,
        _: &mut Vec<MobEvent>,
        _: bool,
    ) -> ControlFlow<AiPause> {
        fn server_ai(m: &Mob) -> ControlFlow<ControlFlow<AiPause>> {
            let _ = m;
            ControlFlow::Break(ControlFlow::Continue(()))
        }
        match server_ai(&*m) {
            ControlFlow::Break(value) => value,
            ControlFlow::Continue(()) => unreachable!("the row cancels at HEAD"),
        }
    }

    /// A native row that cancels `Mob.serverAiStep` at `HEAD`, installed in the step's slot,
    /// skips all of the piglin's, brute's and hoglin's brain and conversion with it: no memory
    /// runs out or finishes a barter, the sensors neither count down nor scan, and the
    /// zombification neither counts nor converts. The same tick without the row does all of it.
    #[test]
    #[ignore = "daily"]
    fn a_row_cancelling_server_ai_step_skips_the_brain_and_the_conversion() {
        let ran = with_test_world(&[], |w, types| {
            let mut world = w.clone();
            world.player = None;
            for name in [
                "minecraft:piglin",
                "minecraft:piglin_brute",
                "minecraft:hoglin",
            ] {
                let piglin = name == "minecraft:piglin";
                let hoglin = name == "minecraft:hoglin";
                let skipped = server_ai_slot::with_copy(cancelling_row, || {
                    one_tick(&world, about_to_convert(types, name))
                });
                assert_eq!(
                    skipped,
                    After {
                        converted: false,
                        finished_admiring: false,
                        conversion: 300,
                        sensor_wait: 1,
                        repellent: Some([7, 7, 7]),
                        angry_at: Some(3),
                        seen_admire: piglin.then_some(3),
                        held_admire: i32::from(piglin),
                    },
                    "{name}, step cancelled by the row"
                );
                let ran = one_tick(&world, about_to_convert(types, name));
                assert!(ran.converted, "{name} converts when its step runs");
                assert_eq!(ran.angry_at, Some(2), "{name}'s ANGRY_AT runs down");
                assert_eq!(ran.finished_admiring, piglin, "{name} finishes admiring");
                if piglin || hoglin {
                    assert_eq!(
                        (ran.sensor_wait, ran.repellent),
                        (20, None),
                        "{name}'s sensors scan"
                    );
                }
            }
        });
        assert!(ran, "vanilla data is missing");
    }

    /// A stone floor wide enough to walk 16 blocks away on, and `block` at (0, 64, 0).
    fn repellent_floor(
        block: &'static str,
    ) -> impl FnOnce(&mut crate::world::World, &sunrise_world::registry::BlockRegistry) {
        move |world, registry| {
            let stone = registry.default_state("minecraft:stone").unwrap();
            for cx in -3..3 {
                for cz in -3..3 {
                    world
                        .chunks
                        .insert((cx, cz), Arc::new(crate::chunk::Chunk::empty(cx, cz)));
                }
            }
            for x in -48..48 {
                for z in -48..48 {
                    world.set(x, 63, z, stone).unwrap();
                }
            }
            world
                .set(0, 64, 0, registry.default_state(block).unwrap())
                .unwrap();
        }
    }

    /// As [`a_repellent_scanned_this_tick_is_avoided_this_tick`], on a tick where
    /// `Mob.serverAiStep`'s goal selectors only tick the goals already running (an odd `tickCount + id` past the first ticks): the avoid behaviour is the
    /// brain's, which `Brain.startEachNonRunningBehavior` tries on every tick, so it still
    /// starts on the scan's tick.
    #[test]
    #[ignore = "daily"]
    fn a_repellent_scanned_on_a_running_goals_only_tick_is_avoided_that_tick() {
        for (name, block, goal) in [
            (
                "minecraft:piglin",
                "minecraft:soul_lantern",
                "PiglinAvoidRepellent",
            ),
            (
                "minecraft:hoglin",
                "minecraft:warped_fungus",
                "HoglinAvoidRepellent",
            ),
        ] {
            let ran = with_built_test_world(&[], repellent_floor(block), |w, types| {
                let mut world = w.clone();
                world.player = None;
                let mut level = crate::health::TestLevel::new(0);
                let mut events = Vec::new();
                let mut m = Mob::new(
                    2,
                    Arc::new(types.types[name].clone()),
                    Vec3::new(3.5, 64.0, 0.5),
                    0.0,
                );
                // `tickCount` 5, id 2: 7 is odd, so only the running goals tick.
                m.age = 5;
                m.extra.piglin.sensor_wait = 1;
                m.ground.on_ground = true;
                let _ = server_ai_step(&mut m, &world, &mut level.level(), &mut events, false);
                assert_eq!(m.extra.repellent, Some([0, 64, 0]), "{name} scans");
                assert!(
                    m.ai.goals.is_running(goal),
                    "{name}: {:?}",
                    m.ai.goals.running_names()
                );
            });
            assert!(ran, "vanilla data is missing");
        }
    }

    /// `Brain.tick` runs the sensors before the behaviours: on the tick `PiglinSpecificSensor`
    /// finds a soul lantern 3 blocks away, `PiglinAi.avoidRepellent` (the idle activity's
    /// `SetWalkTargetAwayFrom.pos(NEAREST_REPELLENT, ..)`) already walks away from it, as
    /// `HoglinSpecificSensor` and the hoglin's for a warped fungus.
    #[test]
    #[ignore = "daily"]
    fn a_repellent_scanned_this_tick_is_avoided_this_tick() {
        for (name, block, goal) in [
            (
                "minecraft:piglin",
                "minecraft:soul_lantern",
                "PiglinAvoidRepellent",
            ),
            (
                "minecraft:hoglin",
                "minecraft:warped_fungus",
                "HoglinAvoidRepellent",
            ),
        ] {
            let ran = with_built_test_world(
                &[],
                move |world: &mut crate::world::World,
                      registry: &sunrise_world::registry::BlockRegistry| {
                    // A stone floor wide enough to walk 16 blocks away on, and the
                    // repellent at (0, 64, 0).
                    let stone = registry.default_state("minecraft:stone").unwrap();
                    for cx in -3..3 {
                        for cz in -3..3 {
                            world
                                .chunks
                                .insert((cx, cz), Arc::new(crate::chunk::Chunk::empty(cx, cz)));
                        }
                    }
                    for x in -48..48 {
                        for z in -48..48 {
                            world.set(x, 63, z, stone).unwrap();
                        }
                    }
                    world
                        .set(0, 64, 0, registry.default_state(block).unwrap())
                        .unwrap();
                },
                |w, types| {
                    let mut world = w.clone();
                    world.player = None;
                    let mut level = crate::health::TestLevel::new(0);
                    let mut events = Vec::new();
                    let mut m = Mob::new(
                        2,
                        Arc::new(types.types[name].clone()),
                        Vec3::new(3.5, 64.0, 0.5),
                        0.0,
                    );
                    m.extra.piglin.sensor_wait = 1;
                    // Standing on the floor, as after a tick there.
                    m.ground.on_ground = true;
                    let _ = server_ai_step(&mut m, &world, &mut level.level(), &mut events, false);
                    assert_eq!(m.extra.repellent, Some([0, 64, 0]), "{name} scans");
                    assert!(
                        m.ai.goals.is_running(goal),
                        "{name}: {:?}",
                        m.ai.goals.running_names()
                    );
                },
            );
            assert!(ran, "vanilla data is missing");
        }
    }

    /// `Brain.tick` forgets an `ANGRY_AT` whose time to live is already 0 before the
    /// behaviours and `PiglinAi.updateActivity`: without it, a piglin's target that wears gold
    /// is no longer valid and goes, and the piglin stays idle. One tick earlier the memory,
    /// with 0 ticks left, is still there, and the piglin fights.
    #[test]
    #[ignore = "daily"]
    fn an_angry_at_that_runs_out_drops_a_gold_wearer_before_the_activity() {
        let ran = with_test_world(&[], |w, types| {
            let mut world = w.clone();
            let mut player = test_player(Vec3::new(4.5, 64.0, 0.5));
            player.gold_armor = true;
            world.player = Some(player);
            let fight = |anger: i32| {
                let mut level = crate::health::TestLevel::new(0);
                let mut events = Vec::new();
                let mut m = Mob::new(
                    1,
                    Arc::new(types.types["minecraft:piglin"].clone()),
                    Vec3::new(0.5, 64.0, 0.5),
                    0.0,
                );
                m.ai.target = Some(Who::Player);
                m.extra.anger = anger;
                let _ = server_ai_step(&mut m, &world, &mut level.level(), &mut events, false);
                (m.ai.target, m.extra.piglin.activity, angry_at(&m))
            };
            // `ANGRY_AT` with 1 tick left: it counts down to 0 and stays.
            assert_eq!(
                fight(2),
                (Some(Who::Player), Activity::Fight, Some(0)),
                "the last angry tick"
            );
            // `ANGRY_AT` with 0 ticks left: it goes first.
            assert_eq!(fight(1), (None, Activity::Idle, None), "the memory ran out");
        });
        assert!(ran, "vanilla data is missing");
    }

    /// `Piglin.customServerAiStep` is `Brain.tick`, then `PiglinAi.updateActivity`. In
    /// `Brain.tick`, `forgetOutdatedMemories` clears a memory only once its time to live is
    /// already 0 (`MemorySlot.tick`) and otherwise counts it down, so a seen item's
    /// `ADMIRING_ITEM` with one tick left is still there for that tick's `updateActivity`: the
    /// piglin admires through that tick and goes idle on the next.
    #[test]
    #[ignore = "daily"]
    fn a_piglin_admires_through_the_last_tick_of_its_memory() {
        let ran = with_test_world(&[], |w, types| {
            let mut world = w.clone();
            world.player = None;
            let mut level = crate::health::TestLevel::new(0);
            let mut events = Vec::new();
            let mut m = Mob::new(
                1,
                Arc::new(types.types["minecraft:piglin"].clone()),
                Vec3::new(0.5, 64.0, 0.5),
                0.0,
            );
            m.extra.piglin.seen_admire.set(1);
            m.extra.piglin.activity = Activity::Admire;
            let _ = server_ai_step(&mut m, &world, &mut level.level(), &mut events, false);
            assert_eq!(
                (m.extra.piglin.activity, m.extra.piglin.seen_admire.left()),
                (Activity::Admire, Some(0)),
                "the last tick still admires"
            );
            let _ = server_ai_step(&mut m, &world, &mut level.level(), &mut events, false);
            assert_eq!(m.extra.piglin.activity, Activity::Idle);
        });
        assert!(ran, "vanilla data is missing");
    }

    /// A piglin admiring a held gold ingot: its `ADMIRING_ITEM` (`admireGoldItem`) runs out in
    /// `Brain.tick`, where `StopHoldingItemIfNoLongerAdmiring` finishes it (the game barters
    /// the ingot) before `updateActivity`, which then finds the piglin idle. On a tick it also
    /// converts, the finish comes first: the ingot isn't dropped at its feet as an
    /// interrupted admiring would be, and the zombified piglin doesn't carry it.
    #[test]
    #[ignore = "daily"]
    fn a_held_items_admiring_ends_in_the_brain_before_the_activity_and_the_conversion() {
        let ran = with_test_world(&[], |w, types| {
            let mut world = w.clone();
            world.player = None;
            let piglin = |held: i32, conversion: i32| {
                let mut m = Mob::new(
                    1,
                    Arc::new(types.types["minecraft:piglin"].clone()),
                    Vec3::new(0.5, 64.0, 0.5),
                    0.0,
                );
                m.extra.set_slot_id(
                    sunrise_items::equipment::OFFHAND,
                    Some("minecraft:gold_ingot".into()),
                );
                m.extra.using_item = held;
                m.extra.counter2 = conversion;
                m.extra.piglin.activity = Activity::Admire;
                m
            };
            let finished = |events: &[MobEvent]| {
                events
                    .iter()
                    .position(|e| matches!(e, MobEvent::FinishAdmiring { mob: 1 }))
            };
            let mut level = crate::health::TestLevel::new(0);
            // `using_item` keeps the memory as `Ttl` does: at 2, it counts down to its
            // last tick (time to live 0) and stays; at 1, it runs out.
            let mut m = piglin(2, 0);
            let mut events = Vec::new();
            let _ = server_ai_step(&mut m, &world, &mut level.level(), &mut events, false);
            assert_eq!(m.extra.piglin.activity, Activity::Admire, "the last tick");
            assert_eq!(finished(&events), None);
            // Ran out: finished in the brain, and idle in the same tick.
            let mut events = Vec::new();
            let _ = server_ai_step(&mut m, &world, &mut level.level(), &mut events, false);
            assert!(finished(&events).is_some(), "the brain finishes it");
            assert_eq!(m.extra.piglin.activity, Activity::Idle);
            // Running out on the conversion tick.
            let mut m = piglin(1, 300);
            let mut events = Vec::new();
            let _ = server_ai_step(&mut m, &world, &mut level.level(), &mut events, false);
            let convert = events
                .iter()
                .position(|e| matches!(e, MobEvent::Convert { .. }))
                .expect("the piglin converts");
            let finish = finished(&events).expect("the brain finishes the admiring");
            assert!(finish < convert, "finished before the conversion");
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, MobEvent::DropItem { .. })),
                "the ingot is not dropped: {events:?}"
            );
            // What the zombified piglin carries is the game's to settle, once it has handled
            // the `FinishAdmiring` (`game::piglin_conversion_tests`).
        });
        assert!(ran, "vanilla data is missing");
    }

    /// A piglin converting while it walks onto a slime block: `Mob.convertTo` takes its place
    /// where it stood before `travel`, and discards it, so the discarded piglin's block
    /// effects (`Entity.applyEffectsFromBlocks`: `isAffectedByBlocks` is false once removed)
    /// don't run: `SlimeBlock.stepOn` doesn't slow it, as `TurtleEggBlock.stepOn` wouldn't
    /// crack an egg under it. A piglin that doesn't convert is slowed. (A hot floor can't
    /// show it: `isInvulnerableToBase` already spares a removed mob.)
    #[test]
    #[ignore = "daily"]
    fn a_converted_piglin_takes_no_block_effects_after_its_conversion() {
        // Where the zombified piglin took its place, and the discarded piglin's sideways speed.
        let walk = |under: &'static str, conversion: i32| {
            let mut outcome = None;
            let ran = with_built_test_world(
                &[],
                super::hurt_teleport_contact_tests::build(under, "minecraft:air"),
                |w, types| {
                    let mut world = w.clone();
                    world.player = None;
                    let mut level = crate::health::TestLevel::new(0);
                    let mut events = Vec::new();
                    let mut m = Mob::new(
                        1,
                        Arc::new(types.types["minecraft:piglin"].clone()),
                        Vec3::new(0.5, 64.0, 0.5),
                        0.0,
                    );
                    // Walking, and pressed onto the floor so that the move lands it there.
                    m.core.velocity = Vec3::new(0.3, -0.08, 0.0);
                    m.extra.counter2 = conversion;
                    tick(&mut m, &world, &mut level.level(), &mut events);
                    let converted_at = events.iter().find_map(|e| match e {
                        MobEvent::Convert { from, .. } => Some(from.core.position),
                        _ => None,
                    });
                    outcome = Some((converted_at, [m.core.velocity.x, m.core.velocity.z]));
                },
            );
            assert!(ran, "vanilla data is missing");
            outcome.unwrap()
        };
        let (converted_at, on_slime) = walk("minecraft:slime_block", 300);
        assert_eq!(
            converted_at,
            Some(Vec3::new(0.5, 64.0, 0.5)),
            "the zombified piglin takes its place before travel"
        );
        let (_, on_stone) = walk("minecraft:stone", 300);
        assert_eq!(
            on_slime, on_stone,
            "the discarded piglin's stepOn doesn't run"
        );
        let (_, staying_on_slime) = walk("minecraft:slime_block", 0);
        let (_, staying_on_stone) = walk("minecraft:stone", 0);
        assert_ne!(
            staying_on_slime, staying_on_stone,
            "a piglin that doesn't convert is slowed by the slime block"
        );
    }

    /// `PiglinBrute.customServerAiStep` runs `updateActivity` and `maybePlayActivitySound`
    /// inside `Mob.serverAiStep`, which `LivingEntity.aiStep` calls before `travel`: a moving
    /// brute that starts fighting growls where it stood before it moved.
    #[test]
    #[ignore = "daily"]
    fn a_moving_brutes_fight_growl_comes_from_before_travel() {
        let ran = with_test_world(&[], |w, types| {
            let mut world = w.clone();
            world.player = Some(test_player(Vec3::new(4.5, 64.0, 0.5)));
            let mut level = crate::health::TestLevel::new(0);
            let mut events = Vec::new();
            let mut m = Mob::new(
                1,
                Arc::new(types.types["minecraft:piglin_brute"].clone()),
                Vec3::new(0.5, 64.0, 0.5),
                0.0,
            );
            m.ai.target = Some(Who::Player);
            m.extra.piglin.activity = Activity::Idle;
            m.core.velocity = Vec3::new(0.3, 0.0, 0.0);
            let before = [m.core.position.x, m.core.position.y, m.core.position.z];
            tick(&mut m, &world, &mut level.level(), &mut events);
            assert_ne!(
                [m.core.position.x, m.core.position.y, m.core.position.z],
                before,
                "it moved"
            );
            let growls: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    MobEvent::Sound("entity.piglin_brute.angry", at, ..) => Some(*at),
                    _ => None,
                })
                .collect();
            assert!(!growls.is_empty(), "the fight starts with a growl");
            assert!(
                growls.iter().all(|at| *at == before),
                "{growls:?} != {before:?}"
            );
        });
        assert!(ran, "vanilla data is missing");
    }
}
#[cfg(test)]
mod server_ai_slot {
    use super::*;
    use std::cell::Cell;

    pub(super) type Copy = fn(
        &mut Mob,
        &MobWorld<'_>,
        &mut DamageLevel<'_>,
        &mut Vec<MobEvent>,
        bool,
    ) -> ControlFlow<AiPause>;

    std::thread_local! {
        static SLOT: Cell<Option<Copy>> = const { Cell::new(None) };
    }

    pub(super) fn installed() -> Option<Copy> {
        SLOT.get()
    }

    /// Run `f` with `copy` installed in the slot on this thread.
    pub(super) fn with_copy<R>(copy: Copy, f: impl FnOnce() -> R) -> R {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                SLOT.set(None);
            }
        }
        SLOT.set(Some(copy));
        let _restore = Restore;
        f()
    }
}
#[cfg(test)]
mod silverfish_walk_target_tests {
    use super::*;
    use crate::mobs::world::with_built_test_world;

    /// `Silverfish.getWalkTargetValue`: a block standing on an infested host
    /// (a stone-family block) is worth 10, and everywhere else falls through
    /// to the monster's light value. Sunrise treated stone like any other
    /// block, so a silverfish had no reason to walk back into the wall.
    #[test]
    #[ignore = "daily"]
    fn a_silverfish_prefers_a_block_on_an_infested_host() {
        let build = |world: &mut crate::world::World,
                     registry: &sunrise_world::registry::BlockRegistry| {
            let stone = registry.default_state("minecraft:stone").unwrap();
            let dirt = registry.default_state("minecraft:dirt").unwrap();
            for cx in -1..1 {
                for cz in -1..1 {
                    world.chunks.insert(
                        (cx, cz),
                        std::sync::Arc::new(crate::chunk::Chunk::empty(cx, cz)),
                    );
                }
            }
            for x in -4..4 {
                for z in -4..4 {
                    world.set(x, 64, z, stone).unwrap();
                }
            }
            world.set(2, 64, 0, dirt).unwrap();
        };
        let ran = with_built_test_world(&[], build, |w, types| {
            let m = Mob::new(
                1,
                std::sync::Arc::new(types.types["minecraft:silverfish"].clone()),
                Vec3::new(0.5, 65.0, 0.5),
                0.0,
            );
            assert_eq!(
                walk_target_value(&m, w, [0, 65, 0]),
                10.0,
                "standing on stone"
            );
            let dirt = walk_target_value(&m, w, [2, 65, 0]);
            assert!(dirt < 10.0, "standing on dirt falls through, got {dirt}");
        });
        assert!(ran, "vanilla data is missing");
    }
}
#[cfg(test)]
mod trader_llama_no_ai_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    #[ignore = "daily"]
    fn eligible_trader_llama_delay_advances_in_actual_no_ai_tick() {
        let root = std::path::PathBuf::from(
            std::env::var_os("SUNRISE_TEST_RESOURCES").expect("prepared resources required"),
        );
        let mut differences = Vec::new();
        let ran = crate::mobs::world::with_resource_test_world(
            &root,
            &[],
            true,
            true,
            |_, _| {},
            |w, types| {
                let kind = Arc::new(types.types["minecraft:trader_llama"].clone());
                let fresh = || {
                    let mut mob = Mob::new(1, kind.clone(), Vec3::new(4.5, 200.0, 4.5), 0.0);
                    mob.no_ai = true;
                    mob.no_gravity = true;
                    mob.silent = true;
                    mob.extra.ints[0] = 5;
                    mob
                };
                // Existing eligibility stays in the shared helper. These are focused
                // model controls, not runtime claims about real leash/rider sessions.
                let mut trader = Mob::new(
                    50,
                    Arc::new(types.types["minecraft:wandering_trader"].clone()),
                    Vec3::new(30.5, 200.0, 30.5),
                    0.0,
                );
                trader.extra.ints[5] = 13;
                let cow = Mob::new(
                    51,
                    Arc::new(types.types["minecraft:cow"].clone()),
                    Vec3::new(40.5, 200.0, 40.5),
                    0.0,
                );
                let seen = [
                    trader.seen(None, &crate::items::Items::empty()),
                    cow.seen(None, &crate::items::Items::empty()),
                ];
                assert_eq!(seen[0].delay, 13);
                let view = MobWorld {
                    side: crate::motion::dry_side(),
                    variant_tables: None,
                    others: &seen,
                    ..w.clone()
                };
                for guard in [
                    "tame",
                    "persistent",
                    "age-lock",
                    "rider",
                    "other-mob-leash",
                    "player-leash",
                ] {
                    let mut mob = fresh();
                    match guard {
                        "tame" => mob.extra.tame = true,
                        "persistent" => mob.persistent = true,
                        "age-lock" => mob.extra.age_locked = true,
                        "rider" => mob.rider = Some(super::super::equine::Rider::default()),
                        "other-mob-leash" => {
                            mob.extra.leash = Some(super::super::leash::Holder::Mob(51))
                        }
                        "player-leash" => {
                            mob.extra.leash = Some(super::super::leash::Holder::Player)
                        }
                        _ => unreachable!(),
                    }
                    super::super::caravan::trader_llama_tick(&mut mob, &view);
                    assert_eq!(mob.extra.ints[0], 5, "{guard}");
                    assert!(!mob.removed, "{guard}");
                }
                let mut linked = fresh();
                linked.extra.leash = Some(super::super::leash::Holder::Mob(50));
                super::super::caravan::trader_llama_tick(&mut linked, &view);
                assert_eq!(linked.extra.ints[0], 12, "trader delay minus one");

                for initial in [0, 5, 47999] {
                    let mut mob = fresh();
                    mob.extra.ints[0] = initial;
                    mob.health = mob.attrs.max_health - 2.0;
                    let health = mob.health;
                    let steps = if initial == 0 { 1 } else { 5 };
                    for elapsed in 1..=steps {
                        let mut expected_random = mob.random.clone();
                        expected_random.next_int_bound(1000).unwrap(); // Existing Mob.baseTick ambient draw only.
                        let mut test_level = crate::health::TestLevel::new(0);
                        let mut events = Vec::new();
                        tick(&mut mob, w, &mut test_level.level(), &mut events);
                        assert_eq!(mob.age, elapsed as u32, "actual tick reached");
                        assert_eq!(
                            mob.health, health,
                            "NoAI must not run unrelated llama healing"
                        );
                        assert_eq!(
                            mob.random.state(),
                            expected_random.state(),
                            "NoAI must not add the healing draw"
                        );
                        let expected = initial - elapsed;
                        if mob.extra.ints[0] != expected || mob.removed != (expected <= 0) {
                            differences.push((
                                initial,
                                elapsed,
                                expected,
                                mob.extra.ints[0],
                                mob.removed,
                            ));
                        }
                    }
                }
                // The normal-AI caller already reaches the same timer.
                let mut normal = fresh();
                normal.no_ai = false;
                normal.health = normal.attrs.max_health;
                let mut events = Vec::new();
                tick(
                    &mut normal,
                    w,
                    &mut crate::health::TestLevel::new(0).level(),
                    &mut events,
                );
                assert_eq!(normal.extra.ints[0], 4);
            },
        );
        assert!(
            ran,
            "prepared resources must actually admit the mob tick world"
        );
        assert!(
            differences.is_empty(),
            "NoAI trader timer mismatch: {differences:?}"
        );
    }
}
#[cfg(test)]
mod turtle_ambient_tests {
    use super::*;
    use std::sync::Arc;

    fn turtle() -> Mob {
        let mut kind = crate::mobs::sensor_scan_tests::kind();
        let k = Arc::make_mut(&mut kind);
        k.id = "minecraft:turtle".into();
        k.species = Species::Turtle;
        Mob::new(1, kind, Vec3::ZERO, 0.0)
    }

    /// `Turtle.getAmbientSound`: land ambient only for an adult on the ground
    /// and out of water.
    #[test]
    fn a_turtle_is_silent_in_water_in_the_air_and_as_a_baby() {
        let mut m = turtle();
        m.ground.on_ground = true;
        assert!(!turtle_ambient_silent(&m));
        m.ground.on_ground = false;
        assert!(turtle_ambient_silent(&m));
        m.ground.on_ground = true;
        m.fluids.in_water = true;
        assert!(turtle_ambient_silent(&m));
    }
}
#[cfg(test)]
mod villager_ambient_tests {
    use super::*;
    use crate::mobs::world::with_test_world;

    /// The ambient sound one tick of `play_ambient` makes, after `setup`.
    fn sound(
        w: &MobWorld<'_>,
        types: &crate::mobs::MobTypes,
        kind: &str,
        setup: impl FnOnce(&mut Mob),
    ) -> Option<&'static str> {
        let mut m = Mob::new(
            1,
            std::sync::Arc::new(types.types[kind].clone()),
            Vec3::new(0.5, 64.0, 0.5),
            0.0,
        );
        setup(&mut m);
        let mut events = Vec::new();
        play_ambient(&mut m, w, &mut events);
        events.into_iter().find_map(|e| match e {
            MobEvent::Sound(s, ..) => Some(s),
            _ => None,
        })
    }

    /// `Villager.getAmbientSound`: silent while asleep, the trade sound while a
    /// player has its menu open, ambient otherwise. `WanderingTrader` only has
    /// the trade branch.
    #[test]
    #[ignore = "daily"]
    fn a_villager_is_silent_asleep_and_noisy_while_trading() {
        assert!(
            with_test_world(&[], |w, types| {
                assert_eq!(
                    sound(w, types, "minecraft:villager", |_| {}),
                    Some("entity.villager.ambient")
                );
                assert_eq!(
                    sound(w, types, "minecraft:villager", |m| m.extra.flag2 = true),
                    Some("entity.villager.trade")
                );
                assert_eq!(
                    sound(w, types, "minecraft:villager", |m| m.extra.ints[1] = 1),
                    None,
                    "asleep"
                );
                assert_eq!(
                    sound(w, types, "minecraft:villager", |m| {
                        m.extra.ints[1] = 1;
                        m.extra.flag2 = true;
                    }),
                    None,
                    "sleeping wins over trading"
                );
                let trading = |m: &mut Mob| m.extra.flag2 = true;
                assert_eq!(
                    sound(w, types, "minecraft:wandering_trader", trading),
                    Some("entity.wandering_trader.trade")
                );
            }),
            "vanilla data is missing"
        );
    }
}
#[cfg(test)]
mod walk_target_tests {
    use super::*;
    use std::sync::Arc;
    use sunrise_core::geometry::Vec3;

    /// `PathfinderMob.getWalkTargetValue` and its overrides, at three positions
    /// that differ only in the block below. A cow scores grass 10 and mycelium by
    /// the light; a mushroom cow, whose own override replaces Animal's, mycelium
    /// 10 and grass by the light; a monster the negated light; and an enderman, a
    /// pillager and a warden the same 0 everywhere.
    #[test]
    #[ignore = "daily"]
    fn a_stroll_scores_its_ground_the_way_the_jar_does() {
        let ran = crate::mobs::world::with_built_test_world(
            &[],
            |world, registry| {
                let stone = registry.default_state("minecraft:stone").unwrap();
                let grass = registry.default_state("minecraft:grass_block").unwrap();
                let mycelium = registry.default_state("minecraft:mycelium").unwrap();
                for cx in -1..1 {
                    for cz in -1..1 {
                        world
                            .chunks
                            .insert((cx, cz), Arc::new(crate::chunk::Chunk::empty(cx, cz)));
                    }
                }
                for x in -4..4 {
                    for z in -4..4 {
                        world.set(x, 63, z, stone).unwrap();
                    }
                }
                world.set(-2, 63, 0, grass).unwrap();
                world.set(0, 63, 0, stone).unwrap();
                world.set(2, 63, 0, mycelium).unwrap();
            },
            |w, types| {
                let value = |id: &str, x: i32| {
                    let kind = Arc::new(types.types[id].clone());
                    let m = Mob::new(1, kind, Vec3::ZERO, 0.0);
                    walk_target_value(&m, w, [x, 64, 0])
                };
                // The light term of the middle position, which the report quotes.
                let light = w.brightness(0, 64, 0) - 0.5;
                // A cow: grass 10, mycelium and stone by the light.
                assert_eq!(value("minecraft:cow", -2), 10.0, "cow on grass");
                assert_eq!(value("minecraft:cow", 0), light, "cow on stone");
                assert_eq!(value("minecraft:cow", 2), light, "cow on mycelium");
                // A mushroom cow: mycelium 10, grass by the light, not 10.
                assert_eq!(
                    value("minecraft:mooshroom", 2),
                    10.0,
                    "mooshroom on mycelium"
                );
                assert_eq!(
                    value("minecraft:mooshroom", -2),
                    light,
                    "mooshroom on grass"
                );
                // A monster: the negated light, on grass like anywhere else.
                assert_eq!(value("minecraft:zombie", -2), -light, "zombie");
                // The three that score every position the same.
                for flat in [
                    "minecraft:enderman",
                    "minecraft:pillager",
                    "minecraft:warden",
                ] {
                    assert_eq!(value(flat, -2), 0.0, "{flat} on grass");
                    assert_eq!(value(flat, 0), 0.0, "{flat} on stone");
                    assert_eq!(value(flat, 2), 0.0, "{flat} on mycelium");
                }
            },
        );
        // Without the extracted vanilla data the world cannot be built.
        assert!(ran, "vanilla data is missing");
    }
}
#[cfg(test)]
mod warden_push_tests {
    use super::*;
    use crate::mobs::warden::{Pose, set_pose};
    use crate::mobs::world::{test_player, with_test_world};

    #[test]
    #[ignore = "daily"]
    fn a_warden_in_the_ground_does_not_take_collision_pushes() {
        let mut test_level = crate::health::TestLevel::new(0);
        let level = &mut test_level.level();
        assert!(
            with_test_world(&[], |world, types| {
                let mob = |id, kind: &str, x| {
                    Mob::new(
                        id,
                        std::sync::Arc::new(types.types[kind].clone()),
                        Vec3::new(x, 64.0, 0.5),
                        0.0,
                    )
                };
                for pose in [Pose::Emerging, Pose::Digging, Pose::Standing] {
                    let mut warden = mob(1, "minecraft:warden", 0.5);
                    set_pose(&mut warden, pose);
                    let standing = pose == Pose::Standing;
                    assert_eq!(warden.pushable(), standing, "{pose:?}");
                    assert_eq!(
                        warden.seen(None, &crate::items::Items::empty()).pushable,
                        standing,
                        "{pose:?}"
                    );

                    // The warden's tick: an overlapping mob must not move it.
                    let mut cow = mob(2, "minecraft:cow", 1.0);
                    let others = [cow.seen(None, &crate::items::Items::empty())];
                    let mut w = world.clone();
                    w.others = &others;
                    let mut events = Vec::new();
                    push_entities(&mut warden, &w, level, &mut events);
                    assert_eq!(warden.core.velocity.x != 0.0, standing, "mob: {pose:?}");
                    // Non-pushable is not an early return: it still pushes others.
                    assert!(events.iter().any(|e| matches!(
                        e,
                        MobEvent::Push {
                            target: Who::Mob(2),
                            ..
                        }
                    )));

                    // The other mob's tick: the warden's Seen must exclude it.
                    let others = [warden.seen(None, &crate::items::Items::empty())];
                    w.others = &others;
                    events.clear();
                    push_entities(&mut cow, &w, level, &mut events);
                    let pushes_warden = events.iter().any(|e| {
                        matches!(
                            e,
                            MobEvent::Push {
                                target: Who::Mob(1),
                                ..
                            }
                        )
                    });
                    assert_eq!(pushes_warden, standing, "other tick: {pose:?}");

                    // The player branch of the warden's tick has its own target path.
                    w.others = &[];
                    w.player = Some(test_player(Vec3::new(1.0, 64.0, 0.5)));
                    warden.core.velocity = Vec3::ZERO;
                    events.clear();
                    push_entities(&mut warden, &w, level, &mut events);
                    assert_eq!(warden.core.velocity.x != 0.0, standing, "player: {pose:?}");
                }
            }),
            "vanilla data is missing"
        );
    }
}
#[cfg(test)]
mod wither_block_slowdown_tests {
    use super::*;
    use crate::mobs::world::with_built_test_world;
    use std::sync::Arc;
    use sunrise_world::registry::BlockRegistry;

    fn build_with(block: &'static str) -> impl FnOnce(&mut crate::world::World, &BlockRegistry) {
        move |world, registry| {
            let stone = registry.default_state("minecraft:stone").unwrap();
            let state = registry.default_state(block).unwrap();
            for cx in -1..1 {
                for cz in -1..1 {
                    world
                        .chunks
                        .insert((cx, cz), Arc::new(crate::chunk::Chunk::empty(cx, cz)));
                }
            }
            for x in -4..4 {
                for z in -4..4 {
                    world.set(x, 63, z, stone).unwrap();
                }
            }
            world.set(0, 64, 0, state).unwrap();
        }
    }

    fn mob(types: &crate::mobs::MobTypes, id: &str) -> Mob {
        let kind = Arc::new(types.types[id].clone());
        let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.0, 0.5), 0.0);
        register(&mut m);
        m
    }

    /// `SweetBerryBushBlock.entityInside` -> `makeStuckInBlock`: a regular mob
    /// (e.g. cow) is slowed down and its fall distance is reset to 0.
    #[test]
    #[ignore = "daily"]
    fn cow_gets_stuck_in_sweet_berry_bush() {
        let ran =
            with_built_test_world(&[], build_with("minecraft:sweet_berry_bush"), |w, types| {
                let mut m = mob(types, "minecraft:cow");
                m.fall_distance = 4.5;
                m.stuck_multiplier = Vec3::ZERO;
                let mut test_level = crate::health::TestLevel::new(42);
                let mut level = test_level.level();
                let mut events = Vec::new();
                effects_from_blocks(&mut m, w, &mut level, &mut events);
                assert_eq!(m.fall_distance, 0.0, "cow fall distance reset");
                assert_eq!(
                    m.stuck_multiplier,
                    Vec3::new(f64::from(0.8_f32), 0.75, f64::from(0.8_f32)),
                    "cow stuck multiplier applied"
                );
            });
        assert!(ran, "vanilla data is missing");
    }

    /// `PowderSnowBlock.entityInside` -> `makeStuckInBlock`: a regular mob
    /// (e.g. cow) in powder snow is slowed down and its fall distance is reset to 0.
    #[test]
    #[ignore = "daily"]
    fn cow_gets_stuck_in_powder_snow() {
        let ran = with_built_test_world(&[], build_with("minecraft:powder_snow"), |w, types| {
            let mut m = mob(types, "minecraft:cow");
            m.fall_distance = 4.5;
            m.stuck_multiplier = Vec3::ZERO;
            let mut test_level = crate::health::TestLevel::new(42);
            let mut level = test_level.level();
            let mut events = Vec::new();
            effects_from_blocks(&mut m, w, &mut level, &mut events);
            assert_eq!(m.fall_distance, 0.0, "cow fall distance reset");
            assert_eq!(
                m.stuck_multiplier,
                Vec3::new(f64::from(0.9_f32), 1.5, f64::from(0.9_f32)),
                "cow powder snow stuck multiplier applied"
            );
        });
        assert!(ran, "vanilla data is missing");
    }

    /// `WitherBoss.makeStuckInBlock` is a NO-OP: a wither inside sweet berry bush
    /// does not receive stuck multiplier and preserves its fall distance.
    #[test]
    #[ignore = "daily"]
    fn wither_does_not_get_stuck_in_sweet_berry_bush() {
        let ran =
            with_built_test_world(&[], build_with("minecraft:sweet_berry_bush"), |w, types| {
                let mut m = mob(types, "minecraft:wither");
                m.fall_distance = 4.5;
                m.stuck_multiplier = Vec3::ZERO;
                let mut test_level = crate::health::TestLevel::new(42);
                let mut level = test_level.level();
                let mut events = Vec::new();
                effects_from_blocks(&mut m, w, &mut level, &mut events);
                assert_eq!(m.fall_distance, 4.5, "wither fall distance preserved");
                assert_eq!(m.stuck_multiplier, Vec3::ZERO, "wither not slowed");
            });
        assert!(ran, "vanilla data is missing");
    }

    /// `WitherBoss.makeStuckInBlock` is a NO-OP: a wither inside powder snow
    /// does not receive stuck multiplier and preserves its fall distance.
    #[test]
    #[ignore = "daily"]
    fn wither_does_not_get_stuck_in_powder_snow() {
        let ran = with_built_test_world(&[], build_with("minecraft:powder_snow"), |w, types| {
            let mut m = mob(types, "minecraft:wither");
            m.fall_distance = 4.5;
            m.stuck_multiplier = Vec3::ZERO;
            let mut test_level = crate::health::TestLevel::new(42);
            let mut level = test_level.level();
            let mut events = Vec::new();
            effects_from_blocks(&mut m, w, &mut level, &mut events);
            assert_eq!(m.fall_distance, 4.5, "wither fall distance preserved");
            assert_eq!(m.stuck_multiplier, Vec3::ZERO, "wither not slowed");
        });
        assert!(ran, "vanilla data is missing");
    }

    /// `SweetBerryBushBlock.entityInside`: Wither is NOT exempt from damage
    /// when moving through a mature bush (age > 0).
    #[test]
    #[ignore = "daily"]
    fn wither_takes_damage_when_moving_in_mature_sweet_berry_bush() {
        let ran = with_built_test_world(
            &[],
            |world, registry| {
                world.chunks.insert(
                    (0, 0),
                    std::sync::Arc::new(crate::chunk::Chunk::empty(0, 0)),
                );
                let stone = registry.default_state("minecraft:stone").unwrap();
                let default_bush = registry
                    .default_state("minecraft:sweet_berry_bush")
                    .unwrap();
                let mut state = registry.state(default_bush).unwrap().clone();
                state.properties.insert("age".into(), "3".into());
                let mature_bush = registry.id(&state).unwrap();
                for cx in -1..1 {
                    for cz in -1..1 {
                        world
                            .chunks
                            .insert((cx, cz), Arc::new(crate::chunk::Chunk::empty(cx, cz)));
                    }
                }
                for x in -4..4 {
                    for z in -4..4 {
                        world.set(x, 63, z, stone).unwrap();
                    }
                }
                world.set(0, 64, 0, mature_bush).unwrap();
            },
            |w, types| {
                let mut m = mob(types, "minecraft:wither");
                let initial_health = m.health;
                m.previous = Vec3::new(0.5, 64.0, 0.5);
                m.core.position = Vec3::new(0.52, 64.0, 0.5);
                let mut test_level = crate::health::TestLevel::new(42);
                let mut level = test_level.level();
                let mut events = Vec::new();
                effects_from_blocks(&mut m, w, &mut level, &mut events);
                assert_eq!(
                    m.health,
                    initial_health - 0.86,
                    "wither takes sweet berry bush damage through armor"
                );
                assert_eq!(m.stuck_multiplier, Vec3::ZERO, "wither still not slowed");
            },
        );
        assert!(ran, "vanilla data is missing");
    }
}

/// `Mob.serverAiStep`, which `ai_step` calls for a living mob that isn't immobile. With
/// `pause_movement`, it pauses on goal movement, live breeding birth, or a bee's own hurt
/// (`Break`), and the rest of the step resumes later without coming back through here. A native
/// mod takes the step here through `[[native.mixin]]`, where a Java mod's mixin on `serverAiStep`
/// skips it for a tick (#4678): a cancelling `HEAD` makes it return `Continue(())`, and `ai_step`
/// goes on as after the step.
#[sunrise_mod_api_macros::replaceable]
pub(crate) fn server_ai_step(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    pause_movement: bool,
) -> ControlFlow<AiPause> {
    // The staged build's head check: when a native row's copy of this function is
    // installed, the copy runs instead of this body. A test installs its copy here.
    #[cfg(test)]
    if let Some(copy) = server_ai_slot::installed() {
        return copy(m, w, level, events, pause_movement);
    }
    // A Java `int`: past `i32::MAX` it wraps, as there.
    m.ai.no_action_time = m.ai.no_action_time.wrapping_add(1);
    // The start of the piglin's, brute's and hoglin's `Brain.tick`: memories that
    // run out, then the sensors, before the goals that stand in for its behaviours.
    if matches!(
        m.species(),
        Species::Piglin | Species::PiglinBrute | Species::Hoglin
    ) {
        super::piglin::brain_start(m, w, events);
    }
    // The piglin brain's `StartCelebratingIfTargetDead`, before the target goals
    // drop the dead target.
    if m.species() == Species::Piglin {
        super::piglin::celebrate(m, w);
    }
    // A happy ghast set up for its age (ageBoundaryReached runs at once).
    if m.species() == Species::HappyGhast {
        super::happy_ghast::ensure_setup(m, Some(w));
    }
    // A saddled mount follows its rider instead of its goals.
    if super::equine::controlled(m) {
        super::equine::ridden_step(m, w.loop_context);
        return ControlFlow::Continue(());
    }
    super::riders::drive(m, w);
    let tick_count = i64::from(m.age);
    let id_based = tick_count + i64::from(m.core.id);
    let pause_birth = pause_movement && w.asks_live_birth(m.species());
    {
        let BorrowedGoalSelectors {
            mob,
            targets,
            goals,
        } = &mut BorrowedGoalSelectors::new(m);
        let mut cx = Cx { w, level, events };
        let force = !(id_based % 2 != 0 && tick_count > 1);
        // Native mods can install BreathAir in either selector, not just on dolphins.
        for (selector, phase, breed) in [
            (targets, SelectorPhase::Targets, false),
            (goals, SelectorPhase::Goals, pause_birth),
        ] {
            if pause_movement {
                if let Some(paused) = selector.tick_until_pause(mob, &mut cx, force, breed) {
                    return ControlFlow::Break(goal_pause_to_ai(phase, paused));
                }
            } else if force {
                selector.tick(mob, &mut cx);
            } else {
                selector.tick_running(mob, &mut cx, false);
            }
        }
    }
    finish_server_ai_step_from(m, w, level, events, None, pause_movement, pause_birth)
}

/// `Mob.isSunBurnTick`: whether the sun reaches a mob that burns in daylight this tick. On
/// `true` the caller applies the exposure, which may wear its protective equipment instead of
/// igniting it (`burn_undead`). A native mod answers here through `[[native.mixin]]`, where a
/// Java mod's mixin on `isSunBurnTick` spares one mob from the sun (#4678).
#[sunrise_mod_api_macros::replaceable]
pub(crate) fn sun_burn_tick(m: &mut Mob, w: &MobWorld) -> bool {
    // Mob.isSunBurnTick: the monsters_burn attribute, not the sky darkness.
    if m.extra.client_side || !w.monsters_burn {
        return false;
    }
    let (x, y, z) = (
        m.core.position.x.floor() as i32,
        m.eye_y().floor() as i32,
        m.core.position.z.floor() as i32,
    );
    let br = w.brightness(x, y, z);
    let wet = m.fluids.in_water || in_rain(m, w) || in_powder_snow(m, w) || m.was_in_powder_snow;
    br > 0.5 && m.random.next_float() * 30.0 < (br - 0.4) * 2.0 && !wet && w.can_see_sky(x, y, z)
}
