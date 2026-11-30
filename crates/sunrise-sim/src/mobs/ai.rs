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
    Damage, DamageKind, Mob, MobEvent, MobWorld, Species, Who, aquatic,
    control::{BodyRotation, LookControl, MoveControl},
    farm,
    goals::{Cx, GoalSelector},
    hostile,
    nav::Navigation,
    path::{PATH_TYPES, Path},
    push::root_vehicle,
    undead,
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

mod step;
pub(super) use step::inherited_step_sound;

use crate::powder_snow::particle_velocity as powder_snow_particle_velocity;

#[derive(Clone, Debug, Default)]
pub struct Ai {
    /// `Mob.homePosition` and `homeRadius`: where a restricted mob stays
    /// (a lead's holder, a happy ghast's float area).
    pub home: Option<([i32; 3], i32)>,
    /// Mob keeps homePosition even when clearHome makes homeRadius -1.
    /// Active homes still use `home`; this only retains its hidden position.
    last_home_position: [i32; 3],
    pub goals: GoalSelector,
    pub targets: GoalSelector,
    pub nav: Navigation,
    pub(super) navigation_redirect: Option<Box<super::nav::Redirect>>,
    pub mov: MoveControl,
    pub look: LookControl,
    pub body: BodyRotation,
    /// JumpControl.jump (requested this tick).
    pub jump: bool,
    /// LivingEntity.jumping
    pub jumping: bool,
    pub no_jump_delay: i32,
    pub xxa: f32,
    pub yya: f32,
    pub zza: f32,
    pub speed: f32,
    pub target: Option<Who>,
    pub last_hurt_by: Option<Who>,
    pub last_hurt_by_time: i32,
    /// The bare UUID of an unresolved `lastHurtByMob` (see `hurt_by`).
    pub last_hurt_by_ref: Option<[i32; 4]>,
    /// Ticks left during which kills count as player kills.
    pub last_hurt_by_player: i32,
    pub no_action_time: i32,
    pub ai_paused: bool, // A mod paused serverAiStep (`MobRef::set_ai_paused`): mobs/ai_pause.rs.
    pub aggressive: bool,
    pub panicking: bool,
    pub malus: [Option<f32>; PATH_TYPES],
    /// A path computed in canUse and consumed by start.
    pub pending_path: Option<Path>,
    /// `OwnerHurtTargetGoal.timestamp`: the owner's `getLastHurtMobTimestamp` the goal
    /// last started on. On the mob, not the goal, so the mob tick can tell that a pet
    /// has nothing new to read without building the level's player views.
    pub owner_hurt_timestamp: i32,
    /// `OwnerHurtByTargetGoal.timestamp`: the owner's `getLastHurtByMobTimestamp` the
    /// goal last started on. On the mob, not the goal, so the mob tick can tell that a
    /// pet has nothing new to read without building the level's player views.
    pub owner_hurt_by_timestamp: i64,
    /// Sensing: line-of-sight results cached for one tick.
    pub seen_cache: Vec<(Who, bool)>,
    /// Swing animation progress (attackAnim) and ticks.
    pub swing_time: i32,
    pub swinging: bool,
    /// The current swing's `SwingDescription.durationTicks`; 0 is the default 6.
    pub swing_duration: i32,
    /// Walked distance and the next footstep.
    pub steps: super::living::Steps,
}
impl Ai {
    /// `Mob.getHomePosition`, including the position retained by clearHome.
    pub fn home_position(&self) -> [i32; 3] {
        self.home.map_or(self.last_home_position, |(pos, _)| pos)
    }
    /// Adopt only the two persistent home fields after loading Mob data.
    pub fn restore_home(&mut self, pos: [i32; 3], radius: i32) {
        self.last_home_position = pos;
        self.home = (radius != -1).then_some((pos, radius));
    }
    /// `Mob.clearHome`: clear the radius, retaining the position.
    pub fn clear_home(&mut self) {
        self.last_home_position = self.home_position();
        self.home = None;
    }
    /// `Mob.isWithinRestriction(pos)`: an unrestricted mob is within
    /// everywhere.
    pub fn is_within_home(&self, p: [i32; 3]) -> bool {
        self.home
            .is_none_or(|(c, r)| super::goals::within_home(c, r, p))
    }
}
impl Mob {
    /// `LivingEntity.getCurrentSwingDuration`: 6 ticks unless a swing set its own.
    pub fn swing_duration(&self) -> i32 {
        if self.ai.swing_duration > 0 {
            self.ai.swing_duration
        } else {
            6
        }
    }
    /// `SwingState.startIfAble`: a swing past the first half of the current
    /// one restarts it.
    fn start_swing(&mut self, duration: i32) -> bool {
        let half = self.swing_duration() / 2;
        if self.ai.swinging && self.ai.swing_time >= 0 && self.ai.swing_time < half {
            return false;
        }
        self.ai.swing_time = -1;
        self.ai.swinging = true;
        self.ai.swing_duration = duration.max(1);
        true
    }
    /// Whether the current swing is the off hand's (`swing_hand`'s arm
    /// inverted); a swing that named no hand is the main hand's.
    pub fn swing_is_off_hand(&self) -> bool {
        self.extra
            .swing_right_arm
            .is_some_and(|right| right == self.main_arm_left())
    }
    /// `LivingEntity.isSwinging`: a swing is under way, whichever hand it names. The local
    /// player's model mirrors its swing through `swing_right_arm` only.
    pub fn is_swinging(&self) -> bool {
        self.ai.swinging || self.extra.swing_right_arm.is_some()
    }
    /// LivingEntity.swing
    pub fn swing(&mut self) {
        if self.start_swing(6) {
            self.extra.swing_right_arm = None;
            self.extra.swing_stab = false;
        }
    }
    /// `LivingEntity.swing(hand, animation, false)` for a swing of `duration`
    /// ticks (`getModifiedSwingDuration`): the arm is `hand.asArm(mainArm)`.
    pub fn swing_hand(&mut self, off_hand: bool, duration: i32) {
        if self.start_swing(duration) {
            self.extra.swing_right_arm = Some(!off_hand != self.main_arm_left());
            self.extra.swing_stab = false;
        }
    }
    /// `swing_hand` for a swing of `animation`, lengthened or shortened by
    /// this mob's haste, conduit power or mining fatigue
    /// (`LivingEntity.getModifiedSwingDuration`). Whether the swing started
    /// (`SwingState.startIfAble`).
    pub fn swing_hand_modified(
        &mut self,
        off_hand: bool,
        animation: crate::first_person_sim::SwingAnimation,
    ) -> bool {
        let amplifier = |id: &str| {
            self.extra
                .effects
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.amplifier)
        };
        let dig_speed = amplifier("minecraft:haste").max(amplifier("minecraft:conduit_power"));
        let fatigue = amplifier("minecraft:mining_fatigue");
        let duration = crate::first_person_sim::swing_duration(animation, dig_speed, fatigue);
        if self.start_swing(duration) {
            self.extra.swing_right_arm = Some(!off_hand != self.main_arm_left());
            self.extra.swing_stab = animation.kind == 2;
            return true;
        }
        false
    }
}
/// The module implementing a species' behaviour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Farm,
    Undead,
    Hostile,
    Aquatic,
    Generic,
    /// No goals at all (Giant).
    Inert,
    Witch,
    Enderman,
    Tame,
    /// Blazes and ghasts.
    Nether,
    Golem,
    Illager,
    /// Piglins, brutes, hoglins and zoglins.
    Piglin,
    Equine,
    Phantom,
    /// Slimes and magma cubes.
    Cube,
    Guardian,
    Shulker,
    Vex,
    Ravager,
    Wither,
    Allay,
    Villager,
    Trader,
    Breeze,
    Sniffer,
    HappyGhast,
    Warden,
    Creaking,
    /// Nautili and zombie nautili.
    Nautilus,
    Strider,
    Bat,
    Bee,
    Panda,
    PolarBear,
}
pub fn family(s: Species) -> Family {
    use Species as S;
    match s {
        S::Pig | S::Cow | S::Mooshroom | S::Sheep | S::Chicken => Family::Farm,
        S::Zombie
        | S::Husk
        | S::Drowned
        | S::ZombieVillager
        | S::Skeleton
        | S::Stray
        | S::Bogged
        | S::Parched
        | S::WitherSkeleton
        | S::ZombifiedPiglin => Family::Undead,
        S::Creeper | S::Spider | S::CaveSpider | S::Silverfish | S::Endermite => Family::Hostile,
        S::Squid
        | S::GlowSquid
        | S::Cod
        | S::Tadpole
        | S::Salmon
        | S::TropicalFish
        | S::Pufferfish
        | S::Dolphin
        | S::Axolotl => Family::Aquatic,
        S::Giant => Family::Inert,
        S::Witch => Family::Witch,
        S::Wolf | S::Cat => Family::Tame,
        S::Blaze | S::Ghast => Family::Nether,
        S::IronGolem | S::SnowGolem | S::CopperGolem => Family::Golem,
        S::Pillager | S::Vindicator | S::Evoker | S::Illusioner => Family::Illager,
        S::Vex => Family::Vex,
        S::Ravager => Family::Ravager,
        S::Wither => Family::Wither,
        S::Allay => Family::Allay,
        S::Creaking => Family::Creaking,
        S::Villager => Family::Villager,
        S::WanderingTrader => Family::Trader,
        S::Breeze => Family::Breeze,
        S::Sniffer => Family::Sniffer,
        S::HappyGhast => Family::HappyGhast,
        S::Piglin | S::PiglinBrute | S::Hoglin | S::Zoglin => Family::Piglin,
        S::Horse
        | S::Donkey
        | S::Mule
        | S::SkeletonHorse
        | S::ZombieHorse
        | S::Camel
        | S::CamelHusk
        | S::Llama
        | S::TraderLlama => Family::Equine,
        S::Nautilus | S::ZombieNautilus => Family::Nautilus,
        S::Phantom => Family::Phantom,
        S::Enderman => Family::Enderman,
        S::Slime | S::MagmaCube | S::SulfurCube => Family::Cube,
        S::Guardian | S::ElderGuardian => Family::Guardian,
        S::Warden => Family::Warden,
        S::Shulker => Family::Shulker,
        S::Strider => Family::Strider,
        S::Bat => Family::Bat,
        S::Bee => Family::Bee,
        S::Panda => Family::Panda,
        S::PolarBear => Family::PolarBear,
        _ => Family::Generic,
    }
}
/// The `setPathfindingMalus` calls of the vanilla constructors, base classes
/// first: the species' own register may still change them.
fn constructor_maluses(m: &mut Mob) {
    use super::path::PathType as P;
    use Species as S;
    let s = m.species();
    // `Animal()`: no walking through fire, and a wide berth around it.
    let animal = matches!(
        s,
        S::Armadillo
            | S::Axolotl
            | S::Bee
            | S::Camel
            | S::CamelHusk
            | S::Cat
            | S::Chicken
            | S::Cow
            | S::Donkey
            | S::Fox
            | S::Frog
            | S::Goat
            | S::HappyGhast
            | S::Hoglin
            | S::Horse
            | S::Llama
            | S::Mule
            | S::Mooshroom
            | S::Nautilus
            | S::Ocelot
            | S::Panda
            | S::Parrot
            | S::Pig
            | S::PolarBear
            | S::Rabbit
            | S::Sheep
            | S::SkeletonHorse
            | S::Sniffer
            | S::Strider
            | S::TraderLlama
            | S::Turtle
            | S::Wolf
            | S::ZombieHorse
            | S::ZombieNautilus
    );
    // `AbstractVillager()`, `AbstractPiglin()` and `CopperGolem()` say the same.
    if animal
        || matches!(
            s,
            S::Villager | S::WanderingTrader | S::Piglin | S::PiglinBrute | S::CopperGolem
        )
    {
        m.set_malus(P::FireInNeighbor, 16.0);
        m.set_malus(P::Fire, -1.0);
    }
    match s {
        S::Fox => {
            m.set_malus(P::DamagingInNeighbor, 0.0);
            m.set_malus(P::Damaging, 0.0);
        }
        S::Parrot => {
            m.set_malus(P::FireInNeighbor, -1.0);
            m.set_malus(P::Fire, -1.0);
            m.set_malus(P::Cocoa, -1.0);
        }
        S::Frog => {
            m.set_malus(P::Water, 4.0);
            m.set_malus(P::Trapdoor, -1.0);
        }
        S::Goat | S::Wolf => {
            m.set_malus(P::PowderSnow, -1.0);
            m.set_malus(P::OnTopOfPowderSnow, -1.0);
        }
        S::CopperGolem => m.set_malus(P::DamagingInNeighbor, 16.0),
        S::Blaze => {
            m.set_malus(P::Water, -1.0);
            m.set_malus(P::Lava, 8.0);
            m.set_malus(P::FireInNeighbor, 0.0);
            m.set_malus(P::Fire, 0.0);
        }
        S::ZombifiedPiglin | S::WitherSkeleton => m.set_malus(P::Lava, 8.0),
        _ => {}
    }
}
/// Brain-backed vanilla `getTarget` overrides. Piglins and hoglins use
/// Sunrise's `ai.target` as the stand-in for their brain memory.
pub fn brain_target(mob: &Mob) -> Option<Option<Who>> {
    Some(match mob.species() {
        Species::Warden => super::warden::brain_target(mob),
        Species::Breeze | Species::Creaking => super::monster_brain::attack_target(mob),
        Species::Axolotl => mob
            .extra
            .animal_brain
            .as_ref()
            .and_then(|b| b.mem.attack_target.value()),
        Species::Frog => super::frog::attack_target(mob),
        Species::Piglin | Species::PiglinBrute | Species::Hoglin | Species::Zoglin => mob.ai.target,
        _ => return None,
    })
}

/// Whether `Brain.setMemory(ATTACK_TARGET, ...)` reaches what the mob's
/// brain acts on (#934): every species [`brain_target`] reads but the frog,
/// whose target belongs to its running tongue attack.
pub fn writes_brain_target(mob: &Mob) -> bool {
    match mob.species() {
        Species::Frog => false,
        Species::Axolotl => mob.extra.animal_brain.is_some(),
        _ => brain_target(mob).is_some(),
    }
}

/// `Brain.setMemory(ATTACK_TARGET, target)` / `eraseMemory` (#934): the
/// memory each brain keeps it in, non-expiring, with `ai.target` mirrored
/// where the brain mirrors it. No species setter side effects. False when
/// [`writes_brain_target`] is false.
pub fn set_brain_target(mob: &mut Mob, target: Option<Who>, player_id: Option<u32>) -> bool {
    if !writes_brain_target(mob) {
        return false;
    }
    match mob.species() {
        Species::Warden => super::warden_brain::mem(mob).set_target(target, player_id),
        Species::Breeze | Species::Creaking => {
            super::monster_brain::set_attack_target(mob, target);
        }
        Species::Axolotl => {
            super::animal_brain::mem(mob).attack_target.set_opt(target);
            mob.ai.target = target;
        }
        // The piglin, piglin brute, hoglin and zoglin brains keep it in the
        // mob's own target slot (what `brain_target` reads).
        _ => mob.ai.target = target,
    }
    true
}

pub fn register(m: &mut Mob) {
    constructor_maluses(m);
    // Raider subclasses call super.registerGoals() first.
    super::raider::register(m);
    match family(m.species()) {
        Family::Farm => farm::register(m),
        Family::Undead => undead::register(m),
        Family::Hostile => hostile::register(m),
        Family::Aquatic => aquatic::register(m),
        // Turtle.registerGoals has its own list, none of the generic goals.
        Family::Generic if m.species() == Species::Turtle => super::turtle::register(m),
        Family::Generic if m.species() == Species::Armadillo => super::armadillo::register(m),
        Family::Generic if m.species() == Species::Frog => super::frog::register(m),
        Family::Generic if m.species() == Species::Fox => super::fox::register(m),
        Family::Generic if m.species() == Species::Parrot => super::parrot::register(m),
        Family::Generic if m.species() == Species::Rabbit => super::rabbit::register(m),
        Family::Generic if m.species() == Species::Ocelot => super::tame::register_ocelot(m),
        Family::Generic => {
            generic(m);
            if m.species() == Species::Frog {
                // `Frog()`: SmoothSwimmingMoveControl(85, 10, 0.02, 0.1, true).
                // The speed attribute is 1.0, so the controller's scaling is
                // what keeps a frog at a walking pace on land.
                m.ai.mov.kind = super::control::MoveKind::SmoothSwimming {
                    max_turn_x: 85.0,
                    max_turn_y: 10.0,
                    in_water: 0.02,
                    outside: 0.1,
                    gravity: true,
                };
            }
            if m.species() == Species::Goat {
                super::goat::register(m);
            }
        }
        Family::Inert => {}
        Family::Witch => super::witch::register(m),
        Family::Tame if m.species() == Species::Cat => super::tame::register_cat(m),
        Family::Tame => super::tame::register(m),
        Family::Nether if m.species() == Species::Ghast => super::nether::register_ghast(m),
        Family::Nether => super::nether::register_blaze(m),
        Family::Golem if m.species() == Species::IronGolem => super::golem::register_iron(m),
        Family::Golem if m.species() == Species::CopperGolem => super::copper_golem::register(m),
        Family::Golem => super::golem::register_snow(m),
        Family::Illager if m.species() == Species::Pillager => super::illager::register_pillager(m),
        Family::Illager if m.species() == Species::Evoker => super::illager::register_evoker(m),
        Family::Illager if m.species() == Species::Illusioner => super::illusioner::register(m),
        Family::Illager => super::illager::register_vindicator(m),
        Family::Equine => super::equine::register(m),
        Family::Phantom => super::phantom::register(m),
        Family::Piglin => match m.species() {
            Species::Piglin => super::piglin::register_piglin(m),
            Species::PiglinBrute => super::piglin::register_brute(m),
            Species::Hoglin => super::piglin::register_hoglin(m),
            _ => super::piglin::register_zoglin(m),
        },
        Family::Enderman => super::enderman::register(m),
        Family::Cube => super::cube::register(m),
        Family::Guardian => super::guardian::register(m),
        Family::Shulker => super::shulker::register(m),
        Family::Vex => super::vex::register(m),
        Family::Ravager => super::ravager::register(m),
        Family::Wither => super::wither::register(m),
        Family::Allay => super::allay::register(m),
        Family::Villager => super::villager::register(m),
        Family::Trader => super::trader::register(m),
        Family::Breeze => super::breeze::register(m),
        Family::Sniffer => super::sniffer::register(m),
        Family::HappyGhast => super::happy_ghast::register(m),
        Family::Warden => super::warden::register(m),
        Family::Creaking => super::creaking::register(m),
        Family::Nautilus => super::nautilus::register(m),
        Family::Strider => super::strider::register(m),
        Family::Bat => super::bat::register(m),
        Family::Bee => super::bee::register(m),
        Family::Panda => super::panda::register(m),
        Family::PolarBear => super::polar_bear::register(m),
    }
    // FloatGoal's constructor lets the navigation float, as do the
    // constructors of these brain-driven and flying mobs. A floater rises
    // 0.04 a tick in Mob.jumpInLiquid, the others 0.3 (the bounce of #542).
    if m.ai.goals.has("Float")
        || matches!(
            m.species(),
            Species::Allay
                | Species::Armadillo
                | Species::Camel
                | Species::Goat
                | Species::Parrot
                | Species::Wither
        )
    {
        m.ai.nav.can_float = true;
    }
}
/// Mob.tick additions that run before the entity tick (cube/creeper fuses, puffing).
fn pre_tick(m: &mut Mob, w: &MobWorld, events: &mut Vec<MobEvent>) {
    if m.species() == Species::SulfurCube {
        // SulfurCube.tick calls tickFuse before super.tick, outside serverAiStep.
        super::sulfur_cube::tick_fuse(m, events);
    }
    if m.species() == Species::Wither && m.alive() {
        super::wither::steer(m);
    }
    if m.species() == Species::Breeze {
        super::breeze::tick(m, w, events);
    }
    match family(m.species()) {
        Family::Hostile => {
            if m.species() == Species::Creeper {
                hostile::creeper_tick(m, events)
            }
        }
        Family::Aquatic => aquatic::tick(m, events),
        _ => {}
    }
}
/// Move controls implemented by the species (MoveKind::Custom).
pub fn custom_move_control(m: &mut Mob, w: &MobWorld, events: &mut Vec<MobEvent>) {
    if m.species() == Species::Drowned {
        return undead::drowned_move_control(m, w);
    }
    if m.species() == Species::Ghast {
        return super::nether::ghast_move_control(m, w);
    }
    if m.species() == Species::HappyGhast {
        return super::happy_ghast::move_control(m, w);
    }
    if m.species() == Species::Phantom {
        return super::phantom::move_control(m);
    }
    if family(m.species()) == Family::Guardian {
        return super::guardian::move_control(m);
    }
    if m.species() == Species::Vex {
        return super::vex::move_control(m);
    }
    match family(m.species()) {
        Family::Aquatic => aquatic::fish_move_control(m),
        Family::Cube => super::cube::move_control(m, events),
        _ => {}
    }
}
/// A fallback for species without bespoke goals yet: animals stroll and
/// panic, monsters hunt the player in melee.
fn generic(m: &mut Mob) {
    use super::goals::*;
    let hostile = m.hostile();
    let g = &mut m.ai.goals;
    if hostile {
        g.add(1, Float);
        g.add(2, MeleeAttack::new(1.0, false));
        g.add(5, Stroll::avoiding_water(0.8));
        g.add(6, LookAtPlayer::new(8.0));
        g.add(6, RandomLookAround::default());
        m.ai.targets.add(1, HurtByTarget::new());
        m.ai.targets.add(2, NearestTarget::player(true));
    } else {
        if m.kind.species == Species::Goat {
            // GoatAi's idle and core behaviours (the ram and long jump
            // activities are not here): panic 2.0, AnimalMakeLove, tempting
            // with goat_food and baby follow at 1.25, then stroll.
            g.add(0, Float);
            g.add(1, Panic::new(2.0));
            g.add(2, Breed::new(1.0));
            g.add(3, Tempt::new(1.25, m.kind.food.clone(), false));
            g.add(4, FollowParent::new(1.25));
            g.add(5, Stroll::avoiding_water(1.0));
            g.add(6, LookAtPlayer::new(6.0));
            g.add(7, RandomLookAround::default());
            return;
        }
        g.add(0, Float);
        g.add(1, Panic::new(1.25));
        g.add(5, Stroll::avoiding_water(1.0));
        g.add(6, LookAtPlayer::new(6.0));
        g.add(7, RandomLookAround::default());
    }
}
/// Subclasses of `net.minecraft.world.entity.monster.Monster`.
pub fn is_monster(s: Species) -> bool {
    use Species as S;
    matches!(
        s,
        S::Zombie
            | S::Husk
            | S::Drowned
            | S::ZombieVillager
            | S::ZombifiedPiglin
            | S::Giant
            | S::Skeleton
            | S::Stray
            | S::Bogged
            | S::Parched
            | S::WitherSkeleton
            | S::Creeper
            | S::Spider
            | S::CaveSpider
            | S::Enderman
            | S::Endermite
            | S::Silverfish
            | S::Witch
            | S::Pillager
            | S::Vindicator
            | S::Evoker
            | S::Illusioner
            | S::Ravager
            | S::Vex
            | S::Piglin
            | S::PiglinBrute
            | S::Zoglin
            | S::Blaze
            | S::Guardian
            | S::ElderGuardian
            | S::Breeze
            | S::Creaking
            | S::Warden
            | S::Wither
    )
}
/// One full entity tick. Returns false when the mob is gone.
/// `Mob.getTarget` / `Mob.setTarget` (`asValidTarget`): a player in creative
/// or spectator mode or in Peaceful is never a mob's target, however the target was set (an
/// alert from another mob included). A `NeutralMob` angry at that player stops
/// being angry (`NeutralMob.updatePersistentAnger`).
fn drop_invalid_player_target(m: &mut Mob, w: &MobWorld) {
    if m.ai.target == Some(Who::Player)
        && w.selected_player()
            .is_some_and(|p| p.creative || p.spectator || w.difficulty.base == 0)
    {
        m.set_ai_target(w, None);
        if matches!(m.species(), Species::ZombifiedPiglin | Species::IronGolem) {
            super::neutral_anger::stop(m);
            m.ai.forget_hurt_by(m.ai.last_hurt_by_time);
        }
    }
}
/// A tick either completed or paused where its owner must provide a mutable host.
#[derive(Debug)]
pub enum TickProgress {
    Complete(bool),
    Paused(Pause),
}

/// Which half of `LivingEntity.aiStep` to continue after an inside-block
/// collector flush pause.
#[derive(Clone, Copy, Debug)]
pub enum InsideResume {
    /// NoAI mob: continue after `effects_from_blocks` (`freeze_tick` -> `push_entities` -> NoAI steps -> `finish_tick`).
    NoAi,
    /// AI mob: continue after `effects_from_blocks` (`freeze_tick` -> `push_entities` -> AI post-steps -> `finish_tick`).
    AiStep,
}

/// A mob's collected `InsideEffects`, paused so the owning `Game` can flush
/// them with a live level loan before freezing and the rest of `aiStep`.
#[derive(Debug)]
pub struct InsidePause {
    pub mob: u32,
    pub join: crate::join_seq::JoinSeq,
    pub effects: mod_api::InsideEffects,
    temperature: InsideTemperature,
    pub resume: InsideResume,
}

/// A point where the tick needs the owning game before it can continue.
#[derive(Debug)]
pub enum Pause {
    Consumption {
        decision: super::fox::Consumption,
    },
    Drink {
        stack: crate::items::ItemStack,
        resume: DrinkResume,
    },
    Breathing {
        air: AirPause,
        /// `Entity.computeSpeed`, read before the tick moved the mob.
        known_speed: Vec3,
    },
    /// The server found changed equipment before the living AI step.
    Equipment {
        first: sunrise_core::equipment_slot::EquipmentSlot,
    },
    /// A breeding goal or brain behaviour finished its decision. Deliver the action before
    /// resuming any later goal, movement or age and love ticks.
    Breeding {
        event: Option<Box<MobEvent>>,
        resume: BreedingResume,
    },
    /// A hit needs its owning level before the tick goes on.
    AfterDamage(DamageResume),
    /// A landing's farmland decision, before its superclass hurt.
    Trample(sunrise_world::block_landing::FarmlandTrample),
    /// A vehicle must propagate the selected fall before this move continues.
    FallToPassengers(super::living::PassengerFall),
    /// A brain was constructed or rebuilt during the tick and needs the owning
    /// game to fire `register_behaviors` with a scoped `ServerHost`.
    RegisterBehaviors {
        stage: BrainStage,
    },
    /// The mob's `InsideEffects` collector is ready to flush against the live level.
    InsideEffects(InsidePause),
    /// `LivingEntity.updatingUsingItem` raised this tick's spear stabs. `LivingEntity.stabAttack`
    /// hurts and pushes each target and slows the attacker (`causeExtraKnockback`) before
    /// `aiStep` moves it, so the owner settles them before resuming. They are the last `events`
    /// of the tick's events; the ones before them (the base tick's sounds, a leash break) keep
    /// their usual delivery.
    Stab {
        events: usize,
    },
}

/// Where a mob tick paused for staged `register_behaviors`.
#[derive(Clone, Copy, Debug)]
pub enum BrainStage {
    /// Brain was just built or rebuilt before running its brain tick.
    BeforeBrain,
    /// Villager brain refreshed itself during `villager::tick_brain`.
    AfterVillagerBrain,
    /// A brain was rebuilt during `AgeableMob.aiStep` (`age_boundary_reached`).
    AfterAgeBoundary { no_ai: bool, after_water: bool },
}

/// The remainder of the mob tick after a drink finishes on its owning level.
#[derive(Debug)]
pub enum DrinkResume {
    Trader,
    Witch,
}

#[derive(Debug)]
pub struct BreedingResume {
    phase: BreedingPhase,
}

#[derive(Debug)]
enum BreedingPhase {
    Goal(super::goals::GoalBreed),
    Brain(super::animal_brain::BrainBreed),
}

#[derive(Debug)]
pub struct DamageResume {
    join: crate::join_seq::JoinSeq,
    tail: DamageTail,
}

#[derive(Debug)]
enum DamageTail {
    Base {
        next: BaseStage,
        known_speed: Vec3,
    },
    Ai {
        next: AiStage,
        no_ai: bool,
    },
    BeeServerAi {
        next: super::bee::ServerAiStage,
    },
    /// The caller's movement slot holds the exact travel or goal stage.
    Movement,
}

#[derive(Debug)]
enum AiStage {
    BlockWalk,
    ResumeBlockWalk(Box<MobBlockWalk>),
    Freeze,
    Push,
    PushTail(PushPhase),
    AfterPush,
    AfterWater,
    DolphinHop,
    Finish,
}

#[derive(Debug)]
struct PushPhase {
    targets: Vec<super::world::PushTarget>,
    player_before_hurt: Option<([i32; 4], u32)>,
}

#[derive(Debug)]
enum BaseStage {
    AfterBurn,
    AfterVoid,
    Air,
    Effects,
    EffectCountdown(EffectPass),
    Finish,
}

enum AiPause {
    Movement(MovementPhase),
    Breed(Box<MobEvent>, BreedingPhase),
    BeeDamage(super::bee::ServerAiStage),
    RegisterBehaviors(BrainStage),
}

fn goal_pause_to_ai(phase: SelectorPhase, pause: super::goals::GoalPause) -> AiPause {
    match pause {
        super::goals::GoalPause::Movement(pause) => {
            AiPause::Movement(MovementPhase::Goal(phase, pause))
        }
        super::goals::GoalPause::Breed(event, pause) => {
            AiPause::Breed(event, BreedingPhase::Goal(pause))
        }
    }
}

#[derive(Debug)]
enum SelectorPhase {
    Targets,
    Goals,
}

#[derive(Debug)]
enum MovementPhase {
    Goal(SelectorPhase, super::goals::GoalMovementPause),
    Travel(super::living::TravelPause),
}

/// A suspended move and the tick state needed once the move finishes.
#[derive(Debug)]
pub struct MobMovement {
    phase: MovementPhase,
}

fn pause_movement(
    m: &Mob,
    movement: &mut Option<MobMovement>,
    phase: MovementPhase,
) -> TickProgress {
    let travel = match &phase {
        MovementPhase::Goal(_, goal) => &goal.movement,
        MovementPhase::Travel(travel) => travel,
    };
    use super::living::MovementAction;
    let pause = match travel.action() {
        MovementAction::Trample(trample) => Pause::Trample(trample),
        MovementAction::SettleHit => Pause::AfterDamage(DamageResume {
            join: m.core.join,
            tail: DamageTail::Movement,
        }),
        MovementAction::Passengers(fall) => Pause::FallToPassengers(fall),
    };
    *movement = Some(MobMovement { phase });
    TickProgress::Paused(pause)
}

/// A mob's air update, decided and waiting for its owner to ask the mods:
/// the entity it concerns, and what was decided.
#[derive(Debug)]
pub struct AirPause {
    pub mob: u32,
    pub step: AirStep,
    join: crate::join_seq::JoinSeq,
    damage: AirDamage,
}

/// What a mob that runs out of air takes, and how it shows.
#[derive(Clone, Copy, Debug)]
enum AirDamage {
    /// `LivingEntity.baseTick`: drowning, with bubbles and a teleport after the hurt.
    Generic,
    /// `WaterAnimal.handleAirSupply`: drowning, without bubbles.
    Drown,
    /// `Axolotl` and `Nautilus.handleAirSupply`: drying out.
    DryOut,
}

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

/// Run a whole mob tick when no owning-host pause is needed by the caller: the
/// mods are not asked about its air, and a fox consumes without a host. Stabs are
/// left in `events` for the caller, after the tick.
pub fn tick(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) -> bool {
    let mut progress = tick_until_pause(m, w, level, events, None);
    loop {
        progress = match progress {
            TickProgress::Complete(kept) => return kept,
            TickProgress::Paused(pause) => settle_hostless(m, w, level, events, pause),
        };
    }
}

/// How far [`tick_until_stab`] ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UntilStab {
    /// The whole tick ran: whether the mob stays.
    Complete(bool),
    /// It stopped after `LivingEntity.updatingUsingItem` raised stabs: they are the last
    /// `events` of the events, and [`resume_hostless_after_stab`] finishes the tick.
    Stabbed { events: usize },
}

/// [`tick`], stopping at [`Pause::Stab`] so the caller settles the stabs in `events` before
/// the mob moves.
pub fn tick_until_stab(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) -> UntilStab {
    let mut progress = tick_until_pause(m, w, level, events, None);
    loop {
        progress = match progress {
            TickProgress::Complete(kept) => return UntilStab::Complete(kept),
            TickProgress::Paused(Pause::Stab { events }) => return UntilStab::Stabbed { events },
            TickProgress::Paused(pause) => settle_hostless(m, w, level, events, pause),
        };
    }
}

/// Finish a hostless tick that [`tick_until_stab`] stopped at its stabs: none of it runs if
/// settling them removed the mob.
pub fn resume_hostless_after_stab(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) -> bool {
    let mut progress = resume_after_stab(m, w, level, events, None);
    loop {
        progress = match progress {
            TickProgress::Complete(kept) => return kept,
            TickProgress::Paused(pause) => settle_hostless(m, w, level, events, pause),
        };
    }
}

/// Settle one pause a hostless tick can reach, without an owning host, and run on to the next.
fn settle_hostless(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    pause: Pause,
) -> TickProgress {
    match pause {
        Pause::Stab { .. } => resume_after_stab(m, w, level, events, None),
        Pause::Consumption { decision } => {
            super::fox::apply_consumption(&decision, w, m, events);
            resume_after_consumption(m, w, level, events, None)
        }
        Pause::Breathing { air, known_speed } => {
            let breath = Some(air.step.vanilla);
            resume_after_breathing(m, w, level, events, air, known_speed, breath, None)
        }
        Pause::Drink { stack, resume } => {
            // The hostless probe runs the same drink's built-in behaviour.
            if stack.potion().unwrap_or(&stack.item) == "minecraft:healing" {
                m.heal(w.loop_context, &|| w.side.hit_reads(), 4.0);
            }
            if let Some(effect) = drink_potion_effect(&stack) {
                m.add_effect_instance(crate::brewing::namespaced(effect.id), effect);
            }
            if &*stack.item == "minecraft:milk_bucket" {
                m.apply_consume_effect(&crate::items::ConsumeEffect::ClearAllEffects);
            }
            m.extra.set_main_hand_stack(None);
            resume_after_drink(m, w, level, events, resume, None)
        }
        Pause::AfterDamage(resume) => resume_after_damage(m, w, level, events, resume, None),
        Pause::Equipment { .. }
        | Pause::Trample(_)
        | Pause::FallToPassengers(_)
        | Pause::RegisterBehaviors { .. }
        | Pause::Breeding { .. } => unreachable!("a hostless tick cannot reach this pause"),
        Pause::InsideEffects(_) => unreachable!("hostless inside-block flush cannot pause"),
    }
}

/// Stop when the living tick needs the owning game. A suspended travel or
/// goal leaves its continuation in the caller's movement slot.
pub fn tick_until_consumption(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    movement: &mut Option<MobMovement>,
) -> TickProgress {
    tick_until_pause(m, w, level, events, Some(movement))
}

fn tick_until_pause(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    movement: Option<&mut Option<MobMovement>>,
) -> TickProgress {
    if m.removed {
        return TickProgress::Complete(false);
    }
    // ServerLevel.tick checks despawning before ticking the entity.
    if !check_despawn(m, w) {
        m.removed = true;
        return TickProgress::Complete(false);
    }
    // Entity.commonTick: `invulnerableTime` counts down before setOldPosAndRot.
    if m.invulnerable_time > 0 {
        m.invulnerable_time -= 1;
    }
    // `Entity.computeSpeed`: what it moved in the last tick.
    let known_speed = m.core.position.subtract(m.previous);
    m.previous = m.core.position;
    m.previous_yaw = m.yaw;
    m.previous_body_yaw = m.body_yaw;
    m.previous_head_yaw = m.head_yaw;
    m.previous_head_pitch = m.head_pitch;
    m.previous_swell = m.swell;
    m.anim.begin_tick();
    super::camel::tick_age(m, w.game_time);
    m.ai.seen_cache.clear();
    super::creaking::check_protection(m, w);
    drop_invalid_player_target(m, w);
    // Mob.tick pre-update hooks (Creeper.tick swells before super.tick).
    pre_tick(m, w, events);
    if m.removed {
        return TickProgress::Complete(false);
    }
    if m.species() == Species::ZombieVillager {
        // ZombieVillager.tick counts the cure down before super.tick, with
        // or without AI (NoAI only skips serverAiStep).
        super::zombie_villager::step(m, &mut Cx { w, level, events });
    }
    super::warden::pre_tick(m, w, events);
    if m.species() == Species::Strider {
        super::strider::pre_tick(m, w, events);
    }
    let progress = base_tick(m, w, level, events);
    finish_base_progress(m, w, level, events, progress, known_speed, movement)
}

fn finish_base_progress(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    progress: BaseTick,
    known_speed: Vec3,
    movement: Option<&mut Option<MobMovement>>,
) -> TickProgress {
    match progress {
        BaseTick::Done => after_base_tick(m, w, level, events, known_speed, movement),
        BaseTick::Air(air) => TickProgress::Paused(Pause::Breathing { air, known_speed }),
        BaseTick::AfterDamage { next } => TickProgress::Paused(Pause::AfterDamage(DamageResume {
            join: m.core.join,
            tail: DamageTail::Base { next, known_speed },
        })),
    }
}

/// Resume a mob after its owner asked `living_breathe`: apply `breath` to the air
/// that was decided on (`None`: the answer was refused, the air stays), then the
/// rest of the base tick and the tick.
pub fn resume_after_breathing(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    air: AirPause,
    known_speed: Vec3,
    breath: Option<Breath>,
    movement: Option<&mut Option<MobMovement>>,
) -> TickProgress {
    if m.removed {
        return TickProgress::Complete(false);
    }
    if let Some(breath) = breath {
        finish_air(m, w, level, events, air.step, air.damage, breath);
    }
    let progress = if m.hurt_needs_owner() && movement.is_some() {
        BaseTick::AfterDamage {
            next: BaseStage::Effects,
        }
    } else {
        continue_base_tick(m, w, level, events, BaseStage::Effects)
    };
    finish_base_progress(m, w, level, events, progress, known_speed, movement)
}

/// Continue the exact tick site after the owning game settled the hit.
pub(super) fn resume_after_damage(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    resume: DamageResume,
    movement: Option<&mut Option<MobMovement>>,
) -> TickProgress {
    if m.removed {
        return TickProgress::Complete(false);
    }
    if m.core.join != resume.join {
        return TickProgress::Complete(true);
    }
    hurt_teleports(m, w, events);
    match resume.tail {
        DamageTail::Base { next, known_speed } => {
            let progress = continue_base_tick(m, w, level, events, next);
            finish_base_progress(m, w, level, events, progress, known_speed, movement)
        }
        DamageTail::Ai { next, no_ai } => {
            continue_ai_tail(m, w, level, events, no_ai, movement.is_some(), next)
        }
        DamageTail::BeeServerAi { next } => {
            let progress = match bee_server_ai_step(m, w, level, events, next) {
                ControlFlow::Continue(()) => {
                    ai_step_after_server_ai(m, w, level, events, movement.is_some())
                }
                ControlFlow::Break(next) => ControlFlow::Break(AiPause::BeeDamage(next)),
            };
            finish_ai_progress(m, w, level, events, movement, progress)
        }
        DamageTail::Movement => resume_movement(
            m,
            w,
            level,
            movement.expect("a game-owned movement returned for a hurt"),
            events,
        ),
    }
}

/// Update item use and detect equipment changes after `Entity.baseTick`.
fn after_base_tick(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    known_speed: Vec3,
    movement: Option<&mut Option<MobMovement>>,
) -> TickProgress {
    if m.impulse_grace_time > 0 {
        m.impulse_grace_time -= 1;
    }
    if m.species() == Species::Rabbit {
        super::rabbit::base_tick(m);
    }
    if !m.alive() && m.death_time >= super::creaking::death_limit(m) {
        // Creaking.tickDeath: a heart's creaking crumbles away.
        if super::creaking::is_creaking(m) && super::creaking::tearing_down(m) {
            super::creaking::tear_down(m, events);
        }
        return TickProgress::Complete(false);
    }
    // LivingEntity.tick: updatingUsingItem, the stab of a spear in use.
    if m.alive() {
        let from = events.len();
        super::spear_use::update_using_item(m, w, known_speed, events);
        if events.len() > from {
            return TickProgress::Paused(Pause::Stab {
                events: events.len() - from,
            });
        }
    }
    after_stab(m, w, level, events, movement)
}

/// Continue `LivingEntity.tick` after `updatingUsingItem`, once its stabs are settled. A
/// callback while settling them (an `EntityMount` of a dismounted target) may have discarded
/// the attacker: then the tick ends there.
pub(super) fn resume_after_stab(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    movement: Option<&mut Option<MobMovement>>,
) -> TickProgress {
    if m.removed {
        return TickProgress::Complete(false);
    }
    after_stab(m, w, level, events, movement)
}

/// `LivingEntity.tick` after `updatingUsingItem`: a wandering trader's drink, then the rest.
fn after_stab(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    movement: Option<&mut Option<MobMovement>>,
) -> TickProgress {
    if m.alive()
        && m.species() == Species::WanderingTrader
        && let Some(stack) = super::trader::tick_drink(m, events)
    {
        return TickProgress::Paused(Pause::Drink {
            stack,
            resume: DrinkResume::Trader,
        });
    }
    after_using_item(m, w, level, events, movement)
}

fn after_using_item(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    movement: Option<&mut Option<MobMovement>>,
) -> TickProgress {
    // LivingEntity.tick -> detectEquipmentUpdates, before the sleep check and aiStep.
    if movement.is_some()
        && !m.removed
        && w.loop_context.side() == LoopSide::Server
        && let Some(items) = w.items
        && let Some(first) =
            super::finalize::detect_equipment_updates(m, w.attributes, items, || {
                mod_api::__private::enabled_listened(mod_api::HookId::LivingEquipmentChange)
            })
    {
        return TickProgress::Paused(Pause::Equipment { first });
    }
    resume_after_equipment(m, w, level, events, movement)
}

/// Continue `finish_server_ai_step` after the owning game flushed staged
/// `register_behaviors` for a freshly built or rebuilt brain.
pub(super) fn resume_after_register_behaviors(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    stage: BrainStage,
    events: &mut Vec<MobEvent>,
    movement: Option<&mut Option<MobMovement>>,
) -> TickProgress {
    let pause_owner = movement.is_some();
    if let BrainStage::AfterAgeBoundary { no_ai, after_water } = stage {
        let next = if after_water {
            AiStage::Finish
        } else {
            AiStage::AfterWater
        };
        return continue_ai_tail(m, w, level, events, no_ai, pause_owner, next);
    }
    let progress = match finish_server_ai_step_from(
        m,
        w,
        level,
        events,
        Some(stage),
        pause_owner,
        pause_owner,
    ) {
        ControlFlow::Continue(()) => ai_step_after_server_ai(m, w, level, events, pause_owner),
        ControlFlow::Break(next) => ControlFlow::Break(next),
    };
    finish_ai_progress(m, w, level, events, movement, progress)
}

/// Continue without redoing base tick, item use or equipment detection.
pub(super) fn resume_after_equipment(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    movement: Option<&mut Option<MobMovement>>,
) -> TickProgress {
    super::sulfur_cube::adopt_body(m);
    let sleep_answer = m
        .extra
        .villager
        .as_deref_mut()
        .and_then(|e| e.may_continue_sleeping.take());
    // LivingEntity.tick checks the bed even for mobs without AI.
    if super::villager::sleeping(m)
        && !sleep_answer.unwrap_or_else(|| {
            super::villager::sleeping_pos(m)
                .is_some_and(|p| w.block_name(p[0], p[1], p[2]).ends_with("_bed"))
        })
    {
        super::villager::stop_sleeping(m, w, events);
    }
    // Fox.aiStep consumes before its super.aiStep, so the hook and its RNG
    // precede goals, travel and block effects at the resumed position.
    if m.species() == Species::Fox
        && !m.no_ai
        && let Some(decision) = super::fox::ai_step_until_consumption(m, w, events)
    {
        return TickProgress::Paused(Pause::Consumption { decision });
    }
    ai_and_finish_tick(m, w, level, events, movement)
}

/// Resume a fox after its item effect, before the living AI/movement step.
pub fn resume_after_consumption(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    movement: Option<&mut Option<MobMovement>>,
) -> TickProgress {
    if m.removed {
        return TickProgress::Complete(false);
    }
    super::fox::before_living_ai_step(m, w);
    ai_and_finish_tick(m, w, level, events, movement)
}

/// Resume the exact tick site after `finishUsingItem` or a witch's potion.
pub(super) fn resume_after_drink(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    resume: DrinkResume,
    movement: Option<&mut Option<MobMovement>>,
) -> TickProgress {
    if m.removed {
        return TickProgress::Complete(false);
    }
    match resume {
        DrinkResume::Trader => after_using_item(m, w, level, events, movement),
        DrinkResume::Witch => {
            super::witch::after_drink(m, events);
            let progress = ai_step(m, w, level, events, movement.is_some());
            finish_ai_progress(m, w, level, events, movement, progress)
        }
    }
}

/// The built-in status effect on either specialty drink's potion contents.
pub fn drink_potion_effect(
    stack: &crate::items::ItemStack,
) -> Option<crate::effects::EffectInstance> {
    let effect = match stack.potion().unwrap_or(&stack.item) {
        "minecraft:water_breathing" => "water_breathing",
        "minecraft:fire_resistance" => "fire_resistance",
        "minecraft:swiftness" => "speed",
        "minecraft:invisibility" => "invisibility",
        _ => return None,
    };
    Some(crate::effects::EffectInstance::new(effect, 3600, 0))
}

fn ai_and_finish_tick(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    movement: Option<&mut Option<MobMovement>>,
) -> TickProgress {
    if super::creaking::is_creaking(m) {
        super::creaking::update(m, w, events);
    }
    if m.no_ai {
        update_fall_flying(m, w, events);
        reset_effect_fall_distance(m);
        // Mob.aiStep still runs without AI: tagged mobs can burn, endermites age.
        burn_undead(m, w, events);
        if m.species() == Species::Endermite {
            super::hostile::endermite_lifetime(m);
        }
        // AbstractHorse.aiStep (it overrides LivingEntity.aiStep, which NoAI
        // doesn't skip) and AbstractHorse.tick: a NoAI horse still swishes
        // its tail before super.aiStep, then heals, grazes and runs its
        // stand counter and animations.
        let horse = super::equine::is_equine(m.species())
            && !super::camel::is_camel(m.species())
            && !super::llama::is_llama(m.species());
        if horse {
            super::equine::tail_tick(m);
        }
        // Guardian.aiStep keeps the air and flops on land before its super.aiStep.
        if matches!(m.species(), Species::Guardian | Species::ElderGuardian) {
            super::guardian::ai_step(m, w, events);
        }
        // LivingEntity.aiStep: without AI there is no serverAiStep and no
        // travel, but the motion below 0.003 is still dropped, the block
        // walk and freezing still run, and pushEntities still runs, so a
        // NoAI mob pushes what it overlaps (and is pushed back by its own
        // push).
        drop_tiny_motion(m);
        let progress = ridden_without_ai(m, w, level, events, movement.is_some());
        return finish_ai_progress(m, w, level, events, movement, progress);
    }
    // Witch.aiStep drinks before super.aiStep; resume at the following magic roll.
    if m.species() == Species::Witch {
        let far = m
            .target_info(w)
            .is_some_and(|t| t.position.distance_squared(m.core.position) > 121.0);
        if let Some(stack) = super::witch::ai_step_until_drink(m, events, far) {
            return TickProgress::Paused(Pause::Drink {
                stack,
                resume: DrinkResume::Witch,
            });
        }
    }
    let progress = ai_step(m, w, level, events, movement.is_some());
    finish_ai_progress(m, w, level, events, movement, progress)
}

/// Resume the rest of the selector or brain, then movement and the rest of this tick.
pub(super) fn resume_after_birth(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    resume: BreedingResume,
    movement: &mut Option<MobMovement>,
) -> TickProgress {
    if m.removed {
        return TickProgress::Complete(false);
    }
    let progress = match resume.phase {
        BreedingPhase::Goal(goal) => {
            let paused = {
                let BorrowedGoalSelectors { mob, goals, .. } = &mut BorrowedGoalSelectors::new(m);
                goals.resume_after_birth(mob, &mut Cx { w, level, events }, goal)
            };
            if let Some(pause) = paused {
                ControlFlow::Break(goal_pause_to_ai(SelectorPhase::Goals, pause))
            } else if m.removed {
                return TickProgress::Complete(false);
            } else {
                match finish_server_ai_step_from(m, w, level, events, None, true, true) {
                    ControlFlow::Continue(()) => ai_step_after_server_ai(m, w, level, events, true),
                    ControlFlow::Break(pause) => ControlFlow::Break(pause),
                }
            }
        }
        BreedingPhase::Brain(brain) => {
            if let Some((event, resume)) =
                super::animal_brain::resume_after_birth(m, w, level, events, brain)
            {
                ControlFlow::Break(AiPause::Breed(event, BreedingPhase::Brain(resume)))
            } else {
                match server_ai_controls(m, w, level, events, false) {
                    ControlFlow::Continue(()) => ai_step_after_server_ai(m, w, level, events, true),
                    ControlFlow::Break(pause) => ControlFlow::Break(pause),
                }
            }
        }
    };
    finish_ai_progress(m, w, level, events, Some(movement), progress)
}

fn finish_ai_progress(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    movement: Option<&mut Option<MobMovement>>,
    progress: ControlFlow<AiPause>,
) -> TickProgress {
    match progress {
        ControlFlow::Continue(()) => start_ai_tail(m, w, level, events, movement.is_some()),
        ControlFlow::Break(AiPause::Movement(phase)) => pause_movement(
            m,
            movement.expect("only a game-owned tick pauses movement"),
            phase,
        ),
        ControlFlow::Break(AiPause::Breed(event, phase)) => TickProgress::Paused(Pause::Breeding {
            event: Some(event),
            resume: BreedingResume { phase },
        }),
        ControlFlow::Break(AiPause::BeeDamage(next)) => {
            TickProgress::Paused(Pause::AfterDamage(DamageResume {
                join: m.core.join,
                tail: DamageTail::BeeServerAi { next },
            }))
        }
        ControlFlow::Break(AiPause::RegisterBehaviors(stage)) => {
            TickProgress::Paused(Pause::RegisterBehaviors { stage })
        }
    }
}

fn start_ai_tail(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    pause_damage: bool,
) -> TickProgress {
    let no_ai = m.no_ai;
    let next = AiStage::BlockWalk;
    if pause_damage && m.hurt_needs_owner() {
        return TickProgress::Paused(Pause::AfterDamage(DamageResume {
            join: m.core.join,
            tail: DamageTail::Ai { next, no_ai },
        }));
    }
    continue_ai_tail(m, w, level, events, no_ai, pause_damage, next)
}

fn continue_ai_tail(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    no_ai: bool,
    pause_damage: bool,
    mut next: AiStage,
) -> TickProgress {
    loop {
        next = match next {
            // `Entity.isAffectedByBlocks` is `!isRemoved() && !noPhysics`: a mob that
            // converted earlier in this tick (`Mob.convertTo` discards it) has no
            // `stepOn` and no block insides.
            AiStage::BlockWalk if m.removed => AiStage::Freeze,
            AiStage::BlockWalk => {
                if !no_ai || super::equine::controlled(m) {
                    m.apply_effects_from_blocks(w, events);
                }
                let mut walk = start_block_walk(m, w, level, events);
                if pause_damage && m.hurt_needs_owner()
                    || !walk.run(m, w, level, events, pause_damage)
                {
                    AiStage::ResumeBlockWalk(Box::new(walk))
                } else {
                    let effects = std::mem::take(&mut walk.effects);
                    if pause_damage && effects.needs_live_owner() {
                        return TickProgress::Paused(Pause::InsideEffects(InsidePause {
                            mob: m.core.id,
                            join: m.core.join,
                            effects,
                            temperature: walk.temperature,
                            resume: if no_ai {
                                InsideResume::NoAi
                            } else {
                                InsideResume::AiStep
                            },
                        }));
                    }
                    flush_mob_inside_hostless(m, w, level, events, effects);
                    walk.temperature.finish(m, w, events);
                    AiStage::Freeze
                }
            }
            AiStage::ResumeBlockWalk(mut walk) => {
                if walk.run(m, w, level, events, pause_damage) {
                    let effects = std::mem::take(&mut walk.effects);
                    if pause_damage && effects.needs_live_owner() {
                        return TickProgress::Paused(Pause::InsideEffects(InsidePause {
                            mob: m.core.id,
                            join: m.core.join,
                            effects,
                            temperature: walk.temperature,
                            resume: if no_ai {
                                InsideResume::NoAi
                            } else {
                                InsideResume::AiStep
                            },
                        }));
                    }
                    flush_mob_inside_hostless(m, w, level, events, effects);
                    walk.temperature.finish(m, w, events);
                    AiStage::Freeze
                } else {
                    AiStage::ResumeBlockWalk(walk)
                }
            }
            AiStage::Freeze => {
                if m.alive() {
                    freeze_tick(m, w, level, events);
                }
                AiStage::Push
            }
            AiStage::Push => push_entities_until_hurt(m, w, level, events, pause_damage)
                .map_or(AiStage::AfterPush, AiStage::PushTail),
            AiStage::PushTail(push) => {
                apply_entity_pushes(m, w, events, push.targets, true, push.player_before_hurt);
                AiStage::AfterPush
            }
            AiStage::AfterPush => {
                if no_ai {
                    ageable_step(m, w, level, events);
                    animal_step(m, events);
                    if m.species() == Species::Chicken {
                        farm::chicken_egg_step(m, events);
                    }
                    if m.species() == Species::Allay {
                        super::allay::passive_heal(m, w.loop_context, w.side);
                        super::allay::update_duplication_cooldown(m);
                    }
                    // AbstractHorse.aiStep, Camel.tick, Bee.aiStep and WanderingTrader.aiStep
                    // have steps without AI.
                    if super::camel::is_camel(m.species())
                        || (super::equine::is_equine(m.species())
                            && !super::llama::is_llama(m.species()))
                    {
                        super::equine::ai_step(m, w, events);
                    }
                    if m.species() == Species::Bee {
                        super::bee::ai_step(m, w);
                    }
                    if m.species() == Species::WanderingTrader {
                        super::trader::ai_step(m, w);
                    }
                }
                hurt_by_water(m, w, level, events);
                if no_ai {
                    hurt_teleports(m, w, events);
                }
                AiStage::AfterWater
            }
            AiStage::AfterWater => {
                if no_ai {
                    // These species' own steps also run outside serverAiStep.
                    if m.species() == Species::Ravager {
                        super::ravager::ai_step(m, w, events);
                    }
                    if family(m.species()) == Family::Aquatic {
                        aquatic::no_ai_step(m, w, events);
                    }
                    super::cube::no_ai_tick(m, w, events);
                    if m.species() == Species::Shulker {
                        super::shulker::shell_tick(m, w, events);
                    }
                    if m.species() == Species::TraderLlama {
                        super::caravan::trader_llama_tick(m, w);
                    }
                    if m.species() == Species::Fox {
                        super::fox::finish_ai_step(m, w, events);
                    }
                    AiStage::Finish
                } else {
                    // Spider.tick: climbing while pressed against a wall.
                    if m.kind.flags.climber {
                        m.climbing = m.ground.horizontal_collision;
                    }
                    ageable_step(m, w, level, events);
                    animal_step(m, events);
                    burn_undead(m, w, events);
                    species_ai_step(m, w, level, events)
                }
            }
            AiStage::DolphinHop => {
                aquatic::dolphin_hop(m);
                AiStage::Finish
            }
            AiStage::Finish => {
                if pause_damage && m.staged_parts.pending_behaviors.is_some() {
                    return TickProgress::Paused(Pause::RegisterBehaviors {
                        stage: BrainStage::AfterAgeBoundary {
                            no_ai,
                            after_water: true,
                        },
                    });
                }
                return TickProgress::Complete(finish_tick(m, w, level, events));
            }
        };
        if pause_damage && m.hurt_needs_owner() {
            return TickProgress::Paused(Pause::AfterDamage(DamageResume {
                join: m.core.join,
                tail: DamageTail::Ai { next, no_ai },
            }));
        }
        if pause_damage && m.staged_parts.pending_behaviors.is_some() {
            let after_water = matches!(next, AiStage::Finish);
            return TickProgress::Paused(Pause::RegisterBehaviors {
                stage: BrainStage::AfterAgeBoundary { no_ai, after_water },
            });
        }
    }
}

/// Resume a mob after the owning `Game` flushed its `InsideEffects` collector
/// with a live level loan.
pub(super) fn resume_after_inside_effects(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    paused: InsidePause,
) -> TickProgress {
    if m.removed || m.core.id != paused.mob || m.core.join != paused.join {
        return TickProgress::Complete(!m.removed);
    }
    let no_ai = matches!(paused.resume, InsideResume::NoAi);
    paused.temperature.finish(m, w, events);
    continue_ai_tail(m, w, level, events, no_ai, true, AiStage::Freeze)
}

/// Resume the exact move, then the remainder of `LivingEntity.aiStep` and the tick.
pub(super) fn resume_movement(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    movement: &mut Option<MobMovement>,
    events: &mut Vec<MobEvent>,
) -> TickProgress {
    let paused = movement.take().expect("the movement pause was stored");
    if m.removed {
        return TickProgress::Complete(false);
    }
    let progress = match paused.phase {
        MovementPhase::Travel(travel) => match travel.resume(m, w, level, events) {
            ControlFlow::Continue(()) => {
                hurt_teleports(m, w, events);
                ControlFlow::Continue(())
            }
            ControlFlow::Break(travel) => {
                ControlFlow::Break(AiPause::Movement(MovementPhase::Travel(travel)))
            }
        },
        MovementPhase::Goal(phase, goal) => {
            let force = goal.force;
            let paused = {
                let BorrowedGoalSelectors {
                    mob,
                    targets,
                    goals,
                } = &mut BorrowedGoalSelectors::new(m);
                let mut cx = Cx { w, level, events };
                let pause_birth = w.asks_live_birth(mob.species());
                let (active, after, breed_active) = match phase {
                    SelectorPhase::Targets => (targets, Some(goals), false),
                    SelectorPhase::Goals => (goals, None, pause_birth),
                };
                if let Some(pause) = active.resume_movement(mob, &mut cx, goal, breed_active) {
                    Some((phase, pause))
                } else if !mob.removed
                    && let Some(goals) = after
                {
                    // `Mob.serverAiStep` ticks the action selector only after
                    // the target selector's last running goal returns.
                    goals
                        .tick_until_pause(mob, &mut cx, force, pause_birth)
                        .map(|pause| (SelectorPhase::Goals, pause))
                } else {
                    None
                }
            };
            if let Some((phase, pause)) = paused {
                ControlFlow::Break(goal_pause_to_ai(phase, pause))
            } else {
                if m.removed {
                    return TickProgress::Complete(false);
                }
                let pause_birth = w.asks_live_birth(m.species());
                match finish_server_ai_step_from(m, w, level, events, None, true, pause_birth) {
                    ControlFlow::Continue(()) => ai_step_after_server_ai(m, w, level, events, true),
                    ControlFlow::Break(pause) => ControlFlow::Break(pause),
                }
            }
        }
    };
    finish_ai_progress(m, w, level, events, Some(movement), progress)
}

/// Resume the living tick after species AI (and the block walk and freezing
/// in `LivingEntity.aiStep`), before animation.
/// Kept as one continuation so an inline action can regain its owning host and
/// then run the same remaining work, in the original order.
#[inline]
pub fn finish_tick(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) -> bool {
    count_fall_fly_ticks(m);
    if m.species() == Species::SulfurCube && m.alive() {
        // SulfurCube.doPush applies the body's contact damage even with NoAI.
        // Player contact keeps its existing player_push route.
        super::sulfur_cube::mob_contacts(m, w, events);
    }
    if m.species() == Species::Rabbit {
        super::rabbit::post_tick(m);
    }
    // Mob.tickHeadTurn -> BodyRotationControl.clientTick (a frozen
    // creaking's waits).
    if m.alive()
        && (!super::creaking::is_creaking(m) || super::creaking::can_move(m))
        && !super::armadillo::scared(m)
    {
        m.body_rotation_tick();
    }
    events.append(&mut m.outbox);
    m.update_walk_animation();
    super::axolotl::tick_animation(m);
    m.anim.end_tick(m.ai.swinging);
    tick_swing(m);
    flower_contact_effects(m, w);
    // The species' own tick after the living tick, with or without AI.
    match m.species() {
        // CopperGolem.tick: updateWeathering.
        Species::CopperGolem => {
            super::copper_golem::update_weathering(m, w, level.random(), events)
        }
        Species::Strider => super::strider::float(m, w),
        Species::Bat => super::bat::tick(m),
        Species::Bee => super::bee::tick(m, level.random()),
        Species::Allay => super::allay::tick(m, w, events),
        Species::Panda => super::panda::tick(m, w, events),
        Species::Villager => super::villager::tick(m, w.game_time),
        // Vex.tick: gravity off on every tick, AI or not.
        Species::Vex => m.no_gravity = true,
        _ => {}
    }
    aquatic::school_tick(m, w, level.random());
    // Dolphin.tick: after super.tick, NoAI restores the species maximum.
    if m.no_ai && m.species() == Species::Dolphin {
        m.air = m.max_air_supply();
    }
    // TraderLlama.maybeDespawn discards the llama in its aiStep: it leaves the
    // level's entity list in this tick, after the rest of its tick ran.
    !(m.removed && m.species() == Species::TraderLlama)
}
/// `LivingEntity.aiStep` after `travel`, with or without AI: the block walk
/// (`applyEffectsFromBlocks`), then the freezing and its hurt, both before
/// `pushEntities` (cramming) and the water's hurt (#1760). `isInPowderSnow`
/// was cleared by `Entity.baseTick`; the walk's FREEZE effect sets it for a
/// powder snow cell on the tick's path, so a hurt that teleports the mob
/// during the walk keeps it.
#[cfg(test)]
fn walk_and_freeze(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) {
    effects_from_blocks(m, w, level, events);
    if m.alive() {
        freeze_tick(m, w, level, events);
    }
}
/// `LivingEntity.aiStep` -> `Entity.applyEffectsFromBlocks` for the blocks
/// that hurt, hold or slide a mob: the cactus (`CactusBlock.entityInside`, 1),
/// the cobweb (stuck at 0.25, 0.05, 0.25), the sweet berry bush
/// (`SweetBerryBushBlock.entityInside`: stuck at 0.8, 0.75, 0.8, and a grown bush pricks for 1 when the mob moved at least 0.003 on X
/// or Z this tick) and the honey block (`honey_slide`). The blocks are those
/// vanilla's own sweep reaches along the mob's move this tick, on the shared
/// inside walk; a part's contact fires mid-walk there.
#[cfg(test)]
pub(crate) fn effects_from_blocks(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) {
    let mut walk = start_block_walk(m, w, level, events);
    walk.run(m, w, level, events, false);
    flush_mob_inside_hostless(m, w, level, events, walk.effects);
    walk.temperature.finish(m, w, events);
}

fn flush_mob_inside_hostless(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    mut effects: mod_api::InsideEffects,
) {
    if effects.is_empty() {
        return;
    }
    let mut access = MobInsideAccess {
        m,
        w,
        level,
        events,
    };
    effects.apply_and_clear(&mut access);
}

fn start_block_walk(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) -> MobBlockWalk {
    // Entity.applyEffectsFromBlocks fixes the tick's movements before stepOn:
    // a hurt below that teleports an enderman or a shulker leaves the scan on
    // the path it had. A stepOn teleport (snapTo) has rewritten the mob's
    // live fields by the time the walk below reads them, so the walk reads
    // these.
    let (tick_from, tick_to) = (m.previous, m.core.position);
    // Block.stepOn for the block under a mob on the ground (`getOnPosLegacy`):
    // MagmaBlock.stepOn's hot floor, 1 damage (a mob never sneaks).
    if m.ground.on_ground && m.alive() {
        // 0.2 below the feet, or the supporting block when the centre is over
        // its edge.
        let [x, y, z] = m.block_on_legacy(w);
        let carefully = matches!(m.species(), Species::Cat | Species::Ocelot)
            && m.extra.pose == super::sync::CROUCHING;
        let state = w.world.block(x, y, z);
        if !carefully
            && w.block_name(x, y, z) == "minecraft:slime_block"
            && let Some(scale) = crate::entities::slime_step_on_scale(m.core.velocity.y)
        {
            m.core.velocity.x *= scale;
            m.core.velocity.z *= scale;
        }
        if !carefully && w.block_name(x, y, z) == "minecraft:magma_block" {
            m.damage(level, 1.0, Damage::of(DamageKind::HotFloor));
            // Enderman.hurtServer finishes before stepOn returns; the scan
            // below still uses the movements captured before that hurt.
            hurt_teleports(m, w, events);
        }
        // TurtleEggBlock.stepOn: unless it steps carefully, an egg under
        // it breaks one time in a hundred (`destroyEgg`), unless it is a turtle
        // or a bat or mob griefing is off (`canDestroyEgg`); the roll is the
        // level's and comes only after those checks.
        if !carefully
            && w.block_name(x, y, z) == "minecraft:turtle_egg"
            && !matches!(m.species(), Species::Turtle | Species::Bat)
            && w.can_grief(m.core.id)
            && level.random().next_int_bound(100).unwrap_or(1) == 0
        {
            events.push(MobEvent::CrackTurtleEgg { pos: [x, y, z] });
        }
        if crate::block_contact::step_listens(state) {
            use crate::block_contact::{Contact, StepContact, StepLevel};
            let step = StepContact {
                contact: Contact {
                    entity: m.core.id as i32,
                    kind: &m.kind.id,
                    state,
                    position: sunrise_core::position::BlockPos::new(x, y, z),
                },
                carefully,
                bounds: m.bounds_at(m.core.position),
            };
            let view =
                if w.loop_context.side() == sunrise_world::native_load_context::LoopSide::Server {
                    StepLevel::Server(level)
                } else {
                    StepLevel::Client(crate::motion::FrictionLevel {
                        world: w.world,
                        registry: w.registry,
                        context: w.loop_context,
                        side: w.side,
                        coefficient: &|id| Some(w.movement.get(id).ok()?.coefficients.friction),
                    })
                };
            for write in crate::block_contact::step_on(view, step, &mut m.core.velocity) {
                if !m.alive() {
                    break;
                }
                apply_entity_write(m, w, level, events, write);
            }
        }
    }
    fn apply_entity_write(
        m: &mut Mob,
        w: &MobWorld,
        level: &mut DamageLevel<'_>,
        events: &mut Vec<MobEvent>,
        write: mod_api::EntityWrite,
    ) {
        let triple = |v: [f64; 3]| Vec3::new(v[0], v[1], v[2]);
        match write {
            mod_api::EntityWrite::Push(v) => {
                m.core.velocity = m.core.velocity.add_vector(triple(v));
            }
            mod_api::EntityWrite::SetMovement(v) => m.core.velocity = triple(v),
            mod_api::EntityWrite::StuckIn(v) => {
                m.fall_distance = 0.0;
                m.stuck_multiplier = triple(v);
            }
            mod_api::EntityWrite::Hurt {
                damage_type,
                amount,
            } => {
                if let Some(named) =
                    super::NamedDamage::from_contact_key(w.side.damage_types(), damage_type)
                {
                    m.damage(level, amount, Damage::of(DamageKind::Named(named)));
                    // The hurt's own teleport, inside it (#1697).
                    hurt_teleports(m, w, events);
                }
            }
            mod_api::EntityWrite::ResetFallDistance => m.fall_distance = 0.0,
            mod_api::EntityWrite::SetFireTicks(ticks) => m.fire_ticks = ticks,
            mod_api::EntityWrite::AddEffect {
                effect,
                duration,
                amplifier,
            } => {
                // `LivingEntity.addEffect`, as the write's contract names: one
                // instance an effect, its attribute modifiers stored.
                if let Some(id) = mod_api::__private::effect_key_id(effect) {
                    m.add_effect(id, duration, i32::from(amplifier));
                }
            }
        }
    }
    // `Entity.checkInsideBlocks` itself, the shared walk: each axis of the
    // move in vanilla's order, a 16-iteration budget, one visited set, the
    // alive check. The mob's own per-block moments run mid-walk where vanilla
    // runs them, and the part's contact fires there too, staged. (This is the
    // parity change: the 0.2-block sampling over every box cell this replaced
    // visited blocks in another order; the walk's own commit carries it.)
    MobBlockWalk {
        movement: sunrise_world::entity_move::MovementRecord {
            from: tick_from,
            to: tick_to,
            original: None,
        },
        stationary: None,
        stationary_done: false,
        travel: Default::default(),
        visited: Default::default(),
        effects: Default::default(),
        temperature: InsideTemperature::read(m),
    }
}

#[derive(Debug)]
struct MobBlockWalk {
    movement: sunrise_world::entity_move::MovementRecord,
    stationary: Option<crate::block_contact::BoxCellSweep>,
    stationary_done: bool,
    travel: crate::block_contact::MovementSweep,
    visited: crate::fast_hash::FxHashSet<i64>,
    effects: mod_api::InsideEffects,
    temperature: InsideTemperature,
}

impl MobBlockWalk {
    fn run(
        &mut self,
        m: &mut Mob,
        w: &MobWorld,
        level: &mut DamageLevel<'_>,
        events: &mut Vec<MobEvent>,
        pause_damage: bool,
    ) -> bool {
        let mut inside = MobInside {
            m,
            w,
            level,
            events,
        };
        let halt = |inside: &MobInside<'_, '_, '_>| pause_damage && inside.m.hurt_needs_owner();
        // Begin at the old box before sweeping the captured movement. The
        // two passes share the visited set and the collector's first step.
        if !self.stationary_done {
            let walk = self.stationary.get_or_insert_with(|| {
                let start = self.movement.from;
                let bounds = inside
                    .m
                    .bounds_at(start)
                    .deflate(Vec3::new(1e-5, 1e-5, 1e-5));
                crate::block_contact::BoxCellSweep::new(bounds, start)
            });
            if matches!(
                walk.run(&mut inside, &mut self.visited, &mut self.effects, halt),
                Ok(false)
            ) {
                return false;
            }
            self.stationary_done = true;
        }
        // Stationary mobs whose deflated box held no contacting block or fluid
        // already checked every cell the zero-length move would re-sweep.
        if self.movement.from == self.movement.to
            && self.movement.original.is_none()
            && self.visited.is_empty()
        {
            return true;
        }
        !matches!(
            self.travel.run(
                &mut inside,
                std::slice::from_ref(&self.movement),
                &mut self.visited,
                &mut self.effects,
                halt
            ),
            Ok(false)
        )
    }
}

/// Hostless backing for [`mod_api::InsideEntityView`] used only in standalone
/// mob unit tests without a live `Game`. Game-owned mob ticks pause and flush
/// through `Game::flush_mob_inside_live` with a live level loan.
pub(super) struct MobInsideAccess<'a, 'w, 'l> {
    pub(super) m: &'a mut Mob,
    pub(super) w: &'a MobWorld<'w>,
    pub(super) level: &'a mut DamageLevel<'l>,
    pub(super) events: &'a mut Vec<MobEvent>,
}

impl MobInsideAccess<'_, '_, '_> {
    fn in_loaded_world(&self, pos: [i32; 3]) -> bool {
        let layout = self.w.world.layout();
        pos[1] >= layout.min_y()
            && pos[1] < layout.max_y()
            && self
                .w
                .world
                .chunks
                .contains_key(&(pos[0] >> 4, pos[2] >> 4))
    }

    fn current_block(&self, pos: [i32; 3]) -> Option<sunrise_world::registry::BlockStateId> {
        if !self.in_loaded_world(pos) {
            return None;
        }
        Some(self.w.world.block(pos[0], pos[1], pos[2]))
    }
}

impl mod_api::InsideEntityAccess for MobInsideAccess<'_, '_, '_> {
    fn id(&self) -> u32 {
        self.m.core.id
    }

    fn kind(&self) -> &str {
        &self.m.kind.id
    }

    fn is_alive(&self) -> bool {
        self.m.alive()
    }

    fn position(&self) -> [f64; 3] {
        [
            self.m.core.position.x,
            self.m.core.position.y,
            self.m.core.position.z,
        ]
    }

    fn delta_movement(&self) -> [f64; 3] {
        [
            self.m.core.velocity.x,
            self.m.core.velocity.y,
            self.m.core.velocity.z,
        ]
    }

    fn fire_ticks(&self) -> i32 {
        self.m.fire_ticks
    }

    fn is_on_fire(&self) -> bool {
        self.m.is_on_fire()
    }

    fn fall_distance(&self) -> f64 {
        self.m.fall_distance
    }

    fn block_state(&self, pos: [i32; 3]) -> Option<mod_api::BlockState> {
        self.current_block(pos)
            .and_then(crate::block_contact::state_to_api)
    }

    fn push(&mut self, delta: [f64; 3]) -> bool {
        if !delta.iter().all(|v| v.is_finite()) {
            return false;
        }
        self.m.core.velocity = self
            .m
            .core
            .velocity
            .add_vector(Vec3::new(delta[0], delta[1], delta[2]));
        true
    }

    fn set_delta_movement(&mut self, velocity: [f64; 3]) -> bool {
        if !velocity.iter().all(|v| v.is_finite()) {
            return false;
        }
        self.m.core.velocity = Vec3::new(velocity[0], velocity[1], velocity[2]);
        true
    }

    fn make_stuck_in_block(&mut self, speed_multiplier: [f64; 3]) -> bool {
        if !speed_multiplier.iter().all(|v| v.is_finite()) {
            return false;
        }
        self.m.fall_distance = 0.0;
        self.m.stuck_multiplier = Vec3::new(
            speed_multiplier[0],
            speed_multiplier[1],
            speed_multiplier[2],
        );
        true
    }

    fn reset_fall_distance(&mut self) {
        self.m.fall_distance = 0.0;
    }

    fn set_remaining_fire_ticks(&mut self, ticks: i32) {
        self.m.fire_ticks = ticks;
    }

    fn add_effect(&mut self, effect: mod_api::EffectKey, duration: i32, amplifier: u8) -> bool {
        let Some(def) = mod_api::__private::effect_index(effect)
            .and_then(sunrise_game_data::potions::effect_by_index)
        else {
            return false;
        };
        self.m
            .try_add_effect(def.id, duration, i32::from(amplifier))
    }

    fn hurt_with_source(
        &mut self,
        damage_type: &str,
        amount: f32,
        direct: Option<mod_api::EntityRef>,
        causing: Option<mod_api::EntityRef>,
    ) -> bool {
        if !amount.is_finite() || amount < 0.0 || direct.is_some() || causing.is_some() {
            return false;
        }
        let Some(kind) = crate::health::resolve_damage_kind(None, damage_type) else {
            return false;
        };
        let hurt = self.m.damage(self.level, amount, Damage::of(kind));
        // The hurt's own teleport, inside it (#1697).
        hurt_teleports(self.m, self.w, self.events);
        hurt
    }

    fn set_block(&mut self, _pos: [i32; 3], _state: mod_api::BlockState) -> bool {
        false
    }

    fn destroy_block(&mut self, _pos: [i32; 3], _drop: bool) -> bool {
        false
    }

    fn apply_effect(&mut self, effect: mod_api::InsideEffect) {
        match effect {
            mod_api::InsideEffect::Freeze => {
                self.m.in_powder_snow = true;
                if can_freeze(self.m, self.w) {
                    self.m.ticks_frozen = (self.m.ticks_frozen + 1)
                        .min(crate::motion::PlayerMotion::TICKS_REQUIRED_TO_FREEZE);
                }
            }
            mod_api::InsideEffect::ClearFreeze => {
                self.m.ticks_frozen = 0;
            }
            mod_api::InsideEffect::FireIgnite => {
                self.m.fire_ignite_contact();
            }
            mod_api::InsideEffect::LavaIgnite => {
                if !self.m.fire_immune() {
                    self.m.ignite_for_ticks(300);
                }
            }
            mod_api::InsideEffect::Extinguish => {
                self.m.fire_ticks = self.m.fire_ticks.min(0);
            }
        }
    }

    fn apply_builtin(&mut self, action: mod_api::__private::BuiltinInsideAction) {
        match action {
            mod_api::__private::BuiltinInsideAction::PowderSnowMelt(pos) => {
                if self.m.is_on_fire() && self.w.can_grief(self.m.core.id) {
                    self.events.push(MobEvent::BreakBlock {
                        pos,
                        drop: false,
                        by: None,
                        breaker: None,
                    });
                }
            }
            mod_api::__private::BuiltinInsideAction::LayeredCauldronExtinguish { .. } => {}
            mod_api::__private::BuiltinInsideAction::FireHurt(damage) => {
                self.hurt_with_source("minecraft:in_fire", damage, None, None);
            }
            mod_api::__private::BuiltinInsideAction::LavaHurt => {
                if !self.m.fire_immune()
                    && self.hurt_with_source("minecraft:lava", 4.0, None, None)
                    && !self.m.silent
                {
                    self.events.push(MobEvent::Sound(
                        "entity.generic.burn",
                        self.m.core.position.components(),
                        0.4,
                        2.0 + self.m.random.next_float() * 0.4,
                    ));
                }
            }
        }
    }
}

/// The mob's view of the shared inside walk: its box, its life, the level's
/// blocks, its own `entityInside` moments (kept as their own code, run
/// mid-walk where vanilla runs them), and the part's contact, fired mid-walk
/// over the level random host the mob's tick already holds.
struct MobInside<'a, 'w, 'l> {
    m: &'a mut Mob,
    w: &'a MobWorld<'w>,
    level: &'a mut DamageLevel<'l>,
    events: &'a mut Vec<MobEvent>,
}

impl crate::block_contact::InsideWalk for MobInside<'_, '_, '_> {
    type Effects = mod_api::InsideEffects;
    type Error = ();
    fn bounds_at(&self, at: Vec3) -> sunrise_core::geometry::Aabb {
        self.m.bounds_at(at)
    }
    fn is_alive(&self) -> bool {
        self.m.alive()
    }
    fn block(&self, at: sunrise_core::position::BlockPos) -> sunrise_world::registry::BlockStateId {
        self.w.world.block(at.x, at.y, at.z)
    }
    fn is_air(&self, state: sunrise_world::registry::BlockStateId) -> bool {
        self.w.facts.is_air(state)
    }
    fn inside_shape(
        &mut self,
        state: sunrise_world::registry::BlockStateId,
        at: sunrise_core::position::BlockPos,
    ) -> crate::block_contact::InsideShape {
        self.w
            .registry
            .state(state)
            .map_or(crate::block_contact::InsideShape::Full, |def| {
                crate::block_contact::cauldron_inside_shape(self.w.collision, state, def, at)
            })
    }
    fn collided_with_fluid(
        &self,
        at: sunrise_core::position::BlockPos,
        from: Vec3,
        to: Vec3,
    ) -> bool {
        crate::entities::swept_fluid_contact(
            self.w.world,
            self.w.fluid_tables,
            at,
            self.bounds_at(from),
            to.subtract(from),
        )
    }
    fn fluid_inside(
        &mut self,
        at: sunrise_core::position::BlockPos,
        _: i32,
        effects: &mut mod_api::InsideEffects,
    ) -> Result<(), ()> {
        crate::block_contact::queue_fluid_effects(
            effects,
            self.w.fluid_tables.fluid(self.block(at)).kind(),
        );
        Ok(())
    }
    fn entity_inside(
        &mut self,
        at: sunrise_core::position::BlockPos,
        state: sunrise_world::registry::BlockStateId,
        _step: i32,
        precise: bool,
        effects: &mut mod_api::InsideEffects,
    ) -> std::result::Result<(), ()> {
        let (x, y, z) = (at.x, at.y, at.z);
        let p = [x, y, z];
        // The parts' contacts, mid-walk: generated dispatch isolates each part
        // into its own staged collector and absorbs it only on normal return.
        if let Some(hooks) = crate::block_contact::HOOKS.get()
            && let Some(dimension) = crate::block_contact::current_level()
            && (hooks.inside_listens)(state)
        {
            let id = self.m.core.id as i32;
            (hooks.inside_fire)(
                self.level,
                dimension,
                id,
                &self.m.kind.id,
                state,
                at,
                precise,
                effects,
            );
        }
        let name = &*self.w.facts.get(state).name;
        crate::block_contact::queue_block_effects(effects, name, state, at);
        match name {
            "minecraft:cactus" => {
                self.m
                    .damage(self.level, 1.0, Damage::of(DamageKind::Cactus));
                // The hurt's own teleport, inside it, as magma's (#1697).
                hurt_teleports(self.m, self.w, self.events);
            }
            // CampfireBlock.entityInside: a lit campfire hurts a
            // living entity by its fire damage (1, soul 2).
            name @ ("minecraft:campfire" | "minecraft:soul_campfire")
                if self.w.prop(x, y, z, "lit") == Some("true") =>
            {
                let damage = if name == "minecraft:campfire" {
                    1.0
                } else {
                    2.0
                };
                self.m
                    .damage(self.level, damage, Damage::of(DamageKind::Campfire));
                // The hurt's own teleport, inside it, as magma's (#1697).
                hurt_teleports(self.m, self.w, self.events);
            }
            // WebBlock.entityInside -> makeStuckInBlock, which a
            // spider ignores for cobwebs and a wither always.
            "minecraft:cobweb"
                if !matches!(
                    self.m.species(),
                    Species::Spider | Species::CaveSpider | Species::Wither
                ) =>
            {
                self.m.fall_distance = 0.0;
                self.m.stuck_multiplier = if self.m.has_effect("minecraft:weaving") {
                    Vec3::new(0.5, 0.25, 0.5)
                } else {
                    Vec3::new(0.25, f64::from(0.05_f32), 0.25)
                };
            }
            "minecraft:sweet_berry_bush"
                if !matches!(self.m.species(), Species::Fox | Species::Bee) =>
            {
                if self.m.species() != Species::Wither {
                    self.m.fall_distance = 0.0;
                    self.m.stuck_multiplier =
                        Vec3::new(f64::from(0.8_f32), 0.75, f64::from(0.8_f32));
                }
                let moved = self.m.previous.subtract(self.m.core.position);
                if self.w.prop(x, y, z, "age") != Some("0")
                    && moved.horizontal_distance_squared() > 0.0
                    && (moved.x.abs() >= f64::from(0.003_f32)
                        || moved.z.abs() >= f64::from(0.003_f32))
                {
                    self.m
                        .damage(self.level, 1.0, Damage::of(DamageKind::SweetBerryBush));
                    // The hurt's own teleport, inside it, as magma's (#1697).
                    hurt_teleports(self.m, self.w, self.events);
                }
            }
            // PowderSnowBlock.entityInside: a living entity is stuck
            // (and forgets its fall) only while the block at its
            // own feet is powder snow.
            "minecraft:powder_snow"
                if self.w.block_name(
                    self.m.core.position.x.floor() as i32,
                    self.m.core.position.y.floor() as i32,
                    self.m.core.position.z.floor() as i32,
                ) == "minecraft:powder_snow" =>
            {
                if self.m.species() != Species::Wither {
                    self.m.fall_distance = 0.0;
                    self.m.stuck_multiplier =
                        Vec3::new(f64::from(0.9_f32), 1.5, f64::from(0.9_f32));
                }
                let known_movement = self
                    .w
                    .controlling_player_movement
                    .unwrap_or(self.m.core.velocity);
                if let Some(velocity) =
                    powder_snow_particle_velocity(known_movement, self.level.random())
                {
                    self.events.push(MobEvent::PowderSnowParticle {
                        at: [
                            self.m.core.position.x,
                            f64::from(y + 1),
                            self.m.core.position.z,
                        ],
                        velocity,
                    });
                }
            }
            "minecraft:honey_block" => honey_slide(self.m, p, self.level, self.events),
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod powder_snow_particle_tests;

/// `HoneyBlock.entityInside` for a mob: a falling mob beside the honey block at
/// `p` slides down it (`isSlidingDown`, `doSlideMovement`, `maybeDoSlideEffects`).
fn honey_slide(m: &mut Mob, p: [i32; 3], level: &mut DamageLevel<'_>, events: &mut Vec<MobEvent>) {
    let old_delta_y = |dy: f64| dy / f64::from(0.98_f32) + 0.08;
    let new_delta_y = |dy: f64| (dy - 0.08) * f64::from(0.98_f32);
    let [x, y, z] = p.map(f64::from);
    let pos = m.core.position;
    if m.ground.on_ground || pos.y > y + 0.9375 - 1.0e-7 || old_delta_y(m.core.velocity.y) >= -0.08
    {
        return;
    }
    let dx = (x + 0.5 - pos.x).abs();
    let dz = (z + 0.5 - pos.z).abs();
    let overlap = 0.4375 + f64::from(m.width()) / 2.0;
    if dx + 1.0e-7 <= overlap && dz + 1.0e-7 <= overlap {
        return;
    }
    // doSlideMovement
    let v = m.core.velocity;
    let old = old_delta_y(v.y);
    m.core.velocity = if old < -0.13 {
        let factor = -0.05 / old;
        Vec3::new(v.x * factor, new_delta_y(-0.05), v.z * factor)
    } else {
        Vec3::new(v.x, new_delta_y(-0.05), v.z)
    };
    m.fall_distance = 0.0;
    // maybeDoSlideEffects: the slide sound (one time in five, unless silent),
    // then the server's entity event 53 (one time in five).
    let sound = level.random().next_int_bound(5).unwrap_or(1) == 0;
    if sound && !m.silent {
        events.push(MobEvent::Sound(
            "block.honey_block.slide",
            [pos.x, pos.y, pos.z],
            1.0,
            1.0,
        ));
    }
    if level.random().next_int_bound(5).unwrap_or(1) == 0 {
        events.push(MobEvent::EntityEvent {
            mob: m.core.id,
            event: 53,
            at: [pos.x, pos.y, pos.z],
        });
    }
}
/// LivingEntity.updateSwingTime.
pub fn tick_swing(m: &mut Mob) {
    let duration = m.swing_duration();
    if m.ai.swinging {
        m.ai.swing_time += 1;
        if m.ai.swing_time >= duration {
            m.ai.swing_time = 0;
            m.ai.swinging = false;
            m.ai.swing_duration = 0;
            m.extra.swing_right_arm = None;
            m.extra.swing_stab = false;
        }
    } else {
        m.ai.swing_time = 0;
    }
    m.anim.attack_anim = m.ai.swing_time as f32 / duration as f32;
}
/// Whether the mob's box, shrunk by 1e-5, touches powder snow. It lives here, beside
/// `sun_burn_tick`, so a replacement copy of that function can name it.
pub(crate) fn in_powder_snow(m: &Mob, w: &MobWorld) -> bool {
    let b = m.bounds().deflate(Vec3::new(1e-5, 1e-5, 1e-5));
    let (min, max) = (b.min_position(), b.max_position());
    for x in min.x.floor() as i32..=max.x.floor() as i32 {
        for y in min.y.floor() as i32..=max.y.floor() as i32 {
            for z in min.z.floor() as i32..=max.z.floor() as i32 {
                if &*w.facts.get(w.world.block(x, y, z)).name == "minecraft:powder_snow" {
                    return true;
                }
            }
        }
    }
    false
}
/// `Entity.isInRain`: rain at the block position, or at the top of the box.
pub(super) fn in_rain(m: &Mob, w: &MobWorld) -> bool {
    let (x, y, z) = (
        m.core.position.x.floor() as i32,
        m.core.position.y.floor() as i32,
        m.core.position.z.floor() as i32,
    );
    let top = (m.core.position.y + f64::from(m.height())).floor() as i32;
    w.raining_at(x, y, z) || w.raining_at(x, top, z)
}
/// `LivingEntity.baseTick` refills a breather's air by 4, then
/// `Axolotl.handleAirSupply` (a mob with AI): water or rain fills it, anywhere
/// else it runs down from the pre-tick value, and at -20 the axolotl dries out.
fn axolotl_air_step(m: &Mob, w: &MobWorld) -> AirStep {
    let breathes = m.fluids.in_water || in_rain(m, w);
    AirStep::own(m.air, super::axolotl::MAX_AIR, breathes)
}
/// `Nautilus.baseTick`: `LivingEntity.baseTick` refills the air of this
/// water breather, then `Nautilus.handleAirSupply` (a mob with AI) takes it
/// back out of water, where the nautilus dries out.
fn nautilus_air_step(m: &mut Mob) -> Option<AirStep> {
    const MAX_AIR: i32 = 300;
    if !m.alive() {
        m.air = MAX_AIR;
        return None;
    }
    Some(AirStep::own(m.air, MAX_AIR, m.fluids.in_water))
}
/// Apply `breath` to the air `step` decided on, and what running out of air does.
fn finish_air(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    step: AirStep,
    damage: AirDamage,
    breath: Breath,
) {
    let Some(drowning) = step.finish(w.loop_context, m.core.id, &m.kind.id, &mut m.air, breath)
    else {
        return;
    };
    match damage {
        AirDamage::Generic => {
            events.push(MobEvent::Drown {
                mob: m.core.id,
                at: [m.core.position.x, m.core.position.y, m.core.position.z],
                bubbles: drowning.bubbles,
            });
            if let Some(amount) = drowning.damage {
                m.damage(level, amount, Damage::of(DamageKind::Drown));
                hurt_teleports(m, w, events);
            }
        }
        AirDamage::Drown | AirDamage::DryOut => {
            if let Some(amount) = drowning.damage {
                let kind = if matches!(damage, AirDamage::Drown) {
                    DamageKind::Drown
                } else {
                    DamageKind::DryOut
                };
                m.damage(level, amount, Damage::of(kind));
            }
        }
    }
}
/// The thin box at a body's eyes `Entity.isInWall` tests: 0.8 of the width wide (a float
/// multiplication) and 1e-6 high.
fn eye_bounds(width: f32, eye: [f64; 3]) -> Aabb {
    let side = f64::from(width * 0.8_f32);
    let half = [side / 2.0, 1.0e-6 / 2.0, side / 2.0];
    let lo = [0, 1, 2].map(|i| eye[i] - half[i]);
    let hi = [0, 1, 2].map(|i| eye[i] + half[i]);
    Aabb::new(
        Vec3::new(lo[0], lo[1], lo[2]),
        Vec3::new(hi[0], hi[1], hi[2]),
    )
}
/// `Entity.isInWall` (minus the noPhysics early-out, which the caller applies):
/// visit every cell covered by the thin eye box and ask whether a suffocating
/// collision shape actually intersects it. Width multiplication is a float.
fn in_wall(
    width: f32,
    eye: [f64; 3],
    mut intersects: impl FnMut(i32, i32, i32, &Aabb) -> bool,
) -> bool {
    let bounds = eye_bounds(width, eye);
    let lo = [
        bounds.min(Axis::X),
        bounds.min(Axis::Y),
        bounds.min(Axis::Z),
    ];
    let hi = [
        bounds.max(Axis::X),
        bounds.max(Axis::Y),
        bounds.max(Axis::Z),
    ];
    let c0 = lo.map(|v| v.floor() as i32);
    let c1 = hi.map(|v| v.floor() as i32);
    (c0[0]..=c1[0])
        .any(|x| (c0[1]..=c1[1]).any(|y| (c0[2]..=c1[2]).any(|z| intersects(x, y, z, &bounds))))
}
/// The state read after stepOn, just before `Entity.checkInsideBlocks`.
#[derive(Debug)]
struct InsideTemperature {
    burning: bool,
    freezing: bool,
    fire_ticks: i32,
}

impl InsideTemperature {
    fn read(m: &Mob) -> Self {
        Self {
            burning: m.is_on_fire(),
            freezing: m.ticks_frozen > 0,
            fire_ticks: m.fire_ticks,
        }
    }

    fn finish(self, m: &mut Mob, w: &MobWorld, events: &mut Vec<MobEvent>) {
        if in_rain(m, w) {
            m.fire_ticks = m.fire_ticks.min(0);
        }
        if w.loop_context.side() == sunrise_world::native_load_context::LoopSide::Server {
            if self.burning && !m.is_on_fire() || self.freezing && m.ticks_frozen == 0 {
                events.push(MobEvent::Sound(
                    "entity.generic.extinguish_fire",
                    m.core.position.components(),
                    0.7,
                    1.6 + (m.random.next_float() - m.random.next_float()) * 0.4,
                ));
            }
            if !m.is_on_fire() && m.fire_ticks <= self.fire_ticks {
                m.fire_ticks = 0;
            }
        }
    }
}

/// `LivingEntity.canBreatheUnderwater`: the live tag, plus the separate
/// overrides for a baby happy ghast or a sulfur cube carrying a block.
fn can_breathe_under_water(m: &Mob, w: &MobWorld<'_>) -> bool {
    w.entity_tag_bit(
        &m.kind,
        crate::items::EntityTypeTags::CAN_BREATHE_UNDER_WATER,
    ) || m.species() == Species::HappyGhast && m.is_baby()
        || m.species() == Species::SulfurCube && crate::mobs::sulfur_cube::has_body(m)
}

/// `IronGolem.decreaseAirSupply` hands back the air it is given (`iload_1;
/// ireturn`), so a golem under water is in `baseTick`'s drowning branch with a
/// consume of 0: it never loses a bubble, never reaches the -20 that hurts, and
/// never refills either, though the tag does not list its type.
fn keeps_its_air(m: &Mob) -> bool {
    m.species() == Species::IronGolem
}

/// `LivingEntity.decreaseAirSupply` starts with `getAttribute(OXYGEN_BONUS)`, and
/// `AttributeMap.getInstance` makes the instance, which `AttributeMap.pack` saves from then on.
fn make_oxygen_bonus(m: &mut Mob, w: &MobWorld) {
    if m.extra.oxygen_bonus_made {
        return;
    }
    m.extra.oxygen_bonus_made = true;
    let seed: Vec<_> = if m.extra.live.built().is_none() {
        crate::entity_nbt::attribute_entries(m)
            .into_iter()
            .map(|(_, entry)| entry)
            .collect()
    } else {
        Vec::new()
    };
    let kind = m.kind.clone();
    m.extra.live.edit(
        w.attributes,
        &kind.id,
        "minecraft:oxygen_bonus",
        true,
        move || seed,
        |_, _| Ok(()),
    );
}

/// `base_tick` finished, or stopped at its air update for the owner to ask
/// the mods (`living_breathe`) with a host.
enum BaseTick {
    Done,
    Air(AirPause),
    AfterDamage { next: BaseStage },
}

fn base_tick(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) -> BaseTick {
    if m.first_tick {
        super::villager::refresh_sleeping_position(m, w);
    }
    // Entity.canSpawnSprintParticle / spawnSprintParticle (a dashing cat or
    // ocelot): a server level drops the particle, but its spot is drawn
    // from the mob's random first.
    // `IronGolem.canSpawnSprintParticle`: moving, and a one in five draw, sprinting or not.
    let spawn = if m.species() == Species::IronGolem {
        let horizontal =
            m.core.velocity.x * m.core.velocity.x + m.core.velocity.z * m.core.velocity.z;
        horizontal > f64::from(2.500_000_3e-7_f32) && m.random.next_int_bound(5).unwrap_or(1) == 0
    } else {
        m.extra.sprinting && !m.fluids.in_water && !m.fluids.in_lava && m.alive()
    };
    if spawn {
        let at = m.block_on_legacy(w);
        let state = w.world.block(at[0], at[1], at[2]);
        if w.facts.get(state).render_shape != crate::blocks::RenderShape::Invisible {
            let _ = (m.random.next_double(), m.random.next_double());
        }
    }
    // Entity.baseTick: `wasInPowderSnow` keeps last tick's walk, and
    // `isInPowderSnow` waits for this tick's walk to set it.
    m.was_in_powder_snow = m.in_powder_snow;
    m.in_powder_snow = false;
    m.was_eye_in_water = m.fluids.eye_in_water;
    m.update_fluids(w, events);
    if m.species() == Species::Drowned {
        super::undead::drowned_update_swimming(m, w);
    }
    // Entity.baseTick counts burn damage and the timer before a wet mob is put out.
    if m.fire_ticks > 0 && m.fire_immune() {
        m.fire_ticks = 0;
    }
    let burning = m.fire_ticks > 0;
    // `Entity.isInLava` is false on the first tick, so a mob loaded in lava burns then.
    if burning && m.fire_ticks % 20 == 0 && (m.first_tick || !m.fluids.in_lava) {
        m.damage(level, 1.0, Damage::of(DamageKind::OnFire));
        hurt_teleports(m, w, events);
        if m.hurt_needs_owner() {
            return BaseTick::AfterDamage {
                next: BaseStage::AfterBurn,
            };
        }
    }
    continue_base_tick(m, w, level, events, BaseStage::AfterBurn)
}

fn continue_base_tick(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    mut next: BaseStage,
) -> BaseTick {
    loop {
        next = match next {
            BaseStage::AfterBurn => {
                if m.fire_ticks > 0 {
                    m.fire_ticks -= 1;
                }
                // Entity.checkBelowWorld: LivingEntity.onBelowWorld hurts 4 a tick.
                if m.core.position.y < f64::from(w.world.bottom_y() - 64) {
                    m.damage(level, 4.0, Damage::of(DamageKind::OutOfWorld));
                    hurt_teleports(m, w, events);
                    if m.hurt_needs_owner() {
                        return BaseTick::AfterDamage {
                            next: BaseStage::AfterVoid,
                        };
                    }
                }
                BaseStage::AfterVoid
            }
            BaseStage::AfterVoid => {
                m.first_tick = false;
                if !m.alive() {
                    next = BaseStage::Effects;
                    continue;
                }
                // LivingEntity.baseTick: a suffocating shape intersects the eye. Entity.isInWall
                // is false under noPhysics, which Vex.tick holds while it ticks.
                let mut scene = crate::collisions::SceneCollisions {
                    world: w.world,
                    binding: w.collision,
                    subject: None,
                };
                // A collider box at the eyes is a wall as well: the crush a moving collider gives.
                let in_collider = m.species() != Species::Vex
                    && sunrise_world::moving_colliders::overlaps(
                        sunrise_world::entity_obstruction::EntityIdentity(u64::from(m.core.id)),
                        eye_bounds(m.width(), [m.core.position.x, m.eye_y(), m.core.position.z]),
                    );
                if in_collider
                    || m.species() != Species::Vex
                        && in_wall(
                            m.width(),
                            [m.core.position.x, m.eye_y(), m.core.position.z],
                            |x, y, z, eye_bounds| {
                                let p = [x, y, z];
                                let state = w.world.block(x, y, z);
                                if !w
                                    .suffocation
                                    .is_suffocating(&mut scene, state, p)
                                    .unwrap_or(false)
                                {
                                    return false;
                                }
                                w.collision
                                    .collision_shape(&mut scene, state, p)
                                    .ok()
                                    .is_some_and(|shape| {
                                        let Ok(eye_shape) = VoxelShape::from_box(*eye_bounds)
                                        else {
                                            return false;
                                        };
                                        shape
                                            .moved(Vec3::new(
                                                f64::from(x),
                                                f64::from(y),
                                                f64::from(z),
                                            ))
                                            .join_is_not_empty(&eye_shape, ShapeOp::AND)
                                            .unwrap_or(false)
                                    })
                            },
                        )
                {
                    m.damage(level, 1.0, Damage::of(DamageKind::InWall));
                    hurt_teleports(m, w, events);
                    if m.hurt_needs_owner() {
                        return BaseTick::AfterDamage {
                            next: BaseStage::Air,
                        };
                    }
                }
                BaseStage::Air
            }
            BaseStage::Air => {
                // Air supply and drowning (WaterAnimal.handleAirSupply for aquatic mobs).
                // Axolotl.baseTick and Nautilus.baseTick: NoAI skips only their own
                // handleAirSupply, so a NoAI one takes LivingEntity.baseTick's path below,
                // under the liveness check made before the in-wall hurt.
                let step = if m.species() == Species::Axolotl && !m.no_ai {
                    Some((axolotl_air_step(m, w), AirDamage::DryOut))
                } else if m.species() == Species::Nautilus && !m.no_ai {
                    nautilus_air_step(m).map(|step| (step, AirDamage::DryOut))
                } else if m.kind.flags.needs_water && m.species() != Species::Nautilus {
                    Some((
                        AirStep::own(m.air, 300, m.fluids.in_water),
                        AirDamage::Drown,
                    ))
                } else {
                    // LivingEntity.baseTick / MobEffectUtil: bubble columns and breathing
                    // effects protect submerged mobs. Nautilus alone holds air rather
                    // than refilling it; Water Breathing or Conduit Power still refill.
                    let submerged = m.fluids.eye_in_water
                        && w.block_name(
                            m.core.position.x.floor() as i32,
                            m.eye_y().floor() as i32,
                            m.core.position.z.floor() as i32,
                        ) != "minecraft:bubble_column";
                    let water_breathing = m.has_effect("minecraft:water_breathing")
                        || m.has_effect("minecraft:conduit_power");
                    let nautilus = m.has_effect("minecraft:breath_of_the_nautilus");
                    let drowns = submerged
                        && !can_breathe_under_water(m, w)
                        && !water_breathing
                        && !nautilus;
                    if drowns && !keeps_its_air(m) {
                        make_oxygen_bonus(m, w);
                    }
                    let held = submerged && nautilus && !water_breathing;
                    let max = m.max_air_supply();
                    let vanilla = Breath {
                        can_breathe: !drowns,
                        consume: if keeps_its_air(m) { 0 } else { 1 },
                        // `increaseAirSupply`: four a tick, except the dolphin's own, which
                        // hands back the whole 4800 maximum however little air it has.
                        refill: if drowns || held {
                            0
                        } else if m.species() == Species::Dolphin {
                            max.saturating_sub(m.air)
                        } else {
                            4
                        },
                    };
                    Some((AirStep::generic(m.air, max, vanilla), AirDamage::Generic))
                };
                if let Some((step, damage)) = step {
                    // The owner asks `living_breathe` with its host between deciding and applying.
                    if crate::breathing::heard() {
                        return BaseTick::Air(AirPause {
                            mob: m.core.id,
                            step,
                            join: m.core.join,
                            damage,
                        });
                    }
                    finish_air(m, w, level, events, step, damage, step.vanilla);
                    if m.hurt_needs_owner() {
                        return BaseTick::AfterDamage {
                            next: BaseStage::Effects,
                        };
                    }
                }
                BaseStage::Effects
            }
            BaseStage::Effects | BaseStage::EffectCountdown(_) => {
                let cursor = match next {
                    BaseStage::EffectCountdown(cursor) => cursor,
                    _ => {
                        if m.species() == Species::Illusioner {
                            super::illusioner::tick(m, events);
                        }
                        if matches!(m.species(), Species::Evoker | Species::Illusioner) {
                            super::illager::cast_particles(m, events);
                        }
                        level.tick_player_memory(m);
                        if let Some((id, _)) = m.last_hurt_mob {
                            let alive = if id == m.core.id {
                                m.alive()
                            } else if let Some(other) = w.live_mobs.and_then(|live| live.find(id)) {
                                other.alive()
                            } else {
                                w.target_info(Who::Mob(id)).map_or_else(
                                    || w.side.living_target_alive(id),
                                    |target| target.alive,
                                )
                            };
                            if !alive {
                                m.last_hurt_mob = None;
                            }
                        }
                        super::hurt_by::base_tick(m, w);
                        EffectPass::new(m)
                    }
                };
                // LivingEntity.baseTick runs tickEffects after the timers count down.
                if let Some(cursor) = tick_effects_until_hurt(
                    m,
                    w.loop_context,
                    level,
                    w.mod_effects,
                    &mut |m| hurt_teleports(m, w, events),
                    true,
                    cursor,
                ) {
                    return BaseTick::AfterDamage {
                        next: BaseStage::EffectCountdown(cursor),
                    };
                }
                BaseStage::Finish
            }
            BaseStage::Finish => {
                if !m.alive() {
                    m.death_time += 1;
                }
                // Hurt sounds of the damage above come before the ambient sound.
                events.append(&mut m.outbox);
                // Mob.baseTick: ambient sounds.
                if m.alive() {
                    let roll = m.random.next_int_bound(1000).unwrap_or(999);
                    let t = m.ambient_timer;
                    // `ambientSoundTime++` and `-getAmbientSoundInterval()`, in int arithmetic.
                    m.ambient_timer = m.ambient_timer.wrapping_add(1);
                    if roll < t {
                        m.ambient_timer = m.ambient_interval().wrapping_neg();
                        super::entity_sounds::ambient(m, w, events);
                    }
                }
                // Entity.baseTick ends with Leashable.tickLeash.
                super::leash::tick(m, w, events);
                return BaseTick::Done;
            }
        };
    }
}
/// `LivingEntity.aiStep`'s freezing, after movement and the block walk and
/// before cramming and the water's hurt, on `isInPowderSnow` as the tick's
/// block walk left it (`m.in_powder_snow`).
fn freeze_tick(m: &mut Mob, w: &MobWorld, level: &mut DamageLevel<'_>, events: &mut Vec<MobEvent>) {
    let in_snow = m.in_powder_snow;
    if !in_snow && m.ticks_frozen == 0 {
        return;
    }
    let can_freeze = can_freeze(m, w);
    if !in_snow || !can_freeze {
        m.ticks_frozen = m.ticks_frozen.wrapping_sub(2).max(0);
    }
    if m.age.is_multiple_of(40) && m.is_fully_frozen() && can_freeze {
        m.damage(level, 1.0, Damage::of(DamageKind::Freeze));
        // Enderman.hurtServer and Shulker.hurtServer teleport inside the hurt (#1697).
        hurt_teleports(m, w, events);
    }
}
/// `Mob.playAmbientSound` on demand: a spawn egg or a mob bucket just placed `m`.
pub fn ambient_sound(m: &mut Mob, w: &MobWorld, events: &mut Vec<MobEvent>) {
    super::entity_sounds::ambient(m, w, events);
}
pub(super) fn play_ambient(m: &mut Mob, w: &MobWorld, events: &mut Vec<MobEvent>) {
    if super::axolotl::is_playing_dead(m) {
        return;
    }
    let sound = match m.species() {
        // Warden.getAmbientSound: by anger, silent while roaring or digging.
        Species::Warden => match super::warden::ambient_sound(m) {
            Some(sound) => sound,
            None => return,
        },
        Species::Zombie | Species::Husk if m.is_baby() => m.kind.sounds[0],
        Species::Drowned if m.fluids.in_water => "entity.drowned.ambient_water",
        // Nautilus/ZombieNautilus.getAmbientSound: by age, under water or on land.
        Species::Nautilus | Species::ZombieNautilus => super::nautilus::sounds(m)[0],
        Species::Enderman if m.ai.target.is_some() => "entity.enderman.scream",
        // Wolf.isAngry reads the persistent anger timer, not the current target.
        Species::Wolf => {
            play_wolf_ambient(m, w.variant_tables(), events);
            return;
        }
        Species::Pig | Species::Cow | Species::Chicken => {
            play_farm_ambient(m, w.variant_tables(), events);
            return;
        }
        Species::Parrot => super::parrot::ambient(m, w),
        // Cat.getAmbientSound: purr in love, purreow one time in four, else ambient (stray_ambient when wild).
        Species::Cat => {
            play_cat_ambient(m, w.variant_tables(), events);
            return;
        }
        // Fox.getAmbientSound: a sleeping fox makes its sleep sound.
        Species::Fox if super::fox::flag(m, super::fox::SLEEPING) => "entity.fox.sleep",
        // Fox.playAmbientSound: the screech at volume 2. Anything else goes to
        // Mob.playAmbientSound, which asks getAmbientSound again (a second draw).
        Species::Fox => {
            if super::fox::awake_ambient(m, w) == super::fox::SCREECH {
                let pitch = m.voice_pitch();
                let at = [m.core.position.x, m.core.position.y, m.core.position.z];
                events.push(MobEvent::Sound(super::fox::SCREECH, at, 2.0, pitch));
                return;
            }
            super::fox::awake_ambient(m, w)
        }
        // Turtle.getAmbientSound: the land ambient only on land and grown up, else silent.
        Species::Turtle if m.fluids.in_water || !m.ground.on_ground || m.is_baby() => return,
        Species::PolarBear if m.is_baby() => "entity.polar_bear.ambient_baby",
        // Turtle.getAmbientSound: only an adult on land makes a sound.
        Species::Turtle if turtle_ambient_silent(m) => return,
        Species::Dolphin if !m.fluids.in_water => "entity.dolphin.ambient",
        Species::Guardian if !m.fluids.in_water => "entity.guardian.ambient_land",
        Species::ElderGuardian if !m.fluids.in_water => "entity.elder_guardian.ambient_land",
        Species::Axolotl if !m.fluids.in_water => "entity.axolotl.idle_air",
        // Villager.getAmbientSound: silent while asleep, the trade sound
        // while a player has its menu open.
        Species::Villager if super::villager::sleeping(m) => return,
        Species::Villager if m.extra.flag2 => "entity.villager.trade",
        // WanderingTrader.getAmbientSound: only the trade branch, it never sleeps.
        Species::WanderingTrader if m.extra.flag2 => "entity.wandering_trader.trade",
        Species::Bat if m.extra.flag && m.random.next_int_bound(4).unwrap_or(1) != 0 => return,
        Species::Allay if m.extra.main_hand_id().is_some() => "entity.allay.ambient_with_item",
        // Strider.getAmbientSound: quiet while panicking or tempted.
        Species::Strider if m.ai.panicking || m.ai.goals.is_running("Tempt") => return,
        // HappyGhast: its own voice; `Mob::voice` plays it at the feet
        // (`Entity.playSound`), never for a Silent ghast, at pitch 1.0.
        Species::HappyGhast => super::happy_ghast::sounds(m)[0],
        // Sniffer.getAmbientSound.
        Species::Sniffer => match super::sniffer::ambient(m) {
            Some(s) => s,
            None => return,
        },
        // Breeze.playAmbientSound: a local sound, nothing drawn.
        Species::Breeze => {
            if let Some(s) = super::breeze::ambient(m) {
                let at = [m.core.position.x, m.core.position.y, m.core.position.z];
                events.push(MobEvent::LocalSound(s, at, 1.0, 1.0));
            }
            return;
        }
        // Creaking.getAmbientSound: silent while awake.
        Species::Creaking if m.extra.flag => return,
        // Shulker.playAmbientSound: silent while closed.
        Species::Shulker if m.extra.counter == 0 => return,
        Species::ZombifiedPiglin if m.ai.target.is_some() => "entity.zombified_piglin.angry",
        Species::Piglin => super::piglin::piglin_ambient(m, w),
        Species::Hoglin => super::piglin::hoglin_ambient(m, w),
        // Zoglin.getAmbientSound: with an attack target, the angry sound.
        Species::Zoglin if m.ai.target.is_some() => "entity.zoglin.angry",
        _ => super::entity_sounds::voices(m)[0],
    };
    let _ = w;
    if !sound.is_empty() {
        m.voice(sound, events);
    }
}
/// `Turtle.getAmbientSound`: `entity.turtle.ambient_land` only when the turtle
/// is out of water, on the ground and not a baby; otherwise `null` (silent).
fn turtle_ambient_silent(m: &Mob) -> bool {
    m.fluids.in_water || !m.ground.on_ground || m.is_baby()
}
/// `Animal.aiStep`: age-based love clearing and countdown, following the age step.
/// Both the normal and NoAI paths run it after the age step.
fn animal_step(m: &mut Mob, events: &mut Vec<MobEvent>) {
    if m.alive() {
        if m.extra.age != 0 {
            m.extra.in_love = 0;
        }
        if m.extra.in_love > 0 {
            m.extra.in_love -= 1;
            if m.extra.in_love % 10 == 0 {
                // The heart's speed and getRandomX/Y/Z, drawn even on the server.
                let (w, h) = (f64::from(m.width()), f64::from(m.height()));
                let r = &mut m.random;
                let velocity = [
                    r.next_gaussian() * 0.02,
                    r.next_gaussian() * 0.02,
                    r.next_gaussian() * 0.02,
                ];
                let x = m.core.position.x + w * (2.0 * r.next_double() - 1.0);
                let y = m.core.position.y + h * r.next_double() + 0.5;
                let z = m.core.position.z + w * (2.0 * r.next_double() - 1.0);
                events.push(MobEvent::ParticleAt {
                    kind: "heart",
                    at: [x, y, z],
                    velocity,
                });
            }
        }
    }
}
/// `AgeableMob.aiStep` runs even when `Mob.serverAiStep` is disabled.
fn ageable_step(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) {
    // AgeableMob.aiStep: a forced age-up's particles (`sendParticles`, so the
    // players are sent them), then the age.
    if m.extra.forced_age_timer > 0 {
        if m.extra.forced_age_timer % 4 == 0 {
            let (w, h) = (f64::from(m.width()), f64::from(m.height()));
            let r = &mut m.random;
            let x = m.core.position.x + w * (2.0 * r.next_double() - 1.0);
            let y = m.core.position.y + h * r.next_double() + 0.5;
            let z = m.core.position.z + w * (2.0 * r.next_double() - 1.0);
            // sendParticles(HAPPY_VILLAGER, x, y, z, 1, 0, 0, 0, 0): exactly there, at rest.
            events.push(MobEvent::LevelParticles {
                kind: "happy_villager",
                at: [x, y, z],
                spread: [0.0; 3],
                speed: 0.0,
                count: 1,
            });
        }
        m.extra.forced_age_timer -= 1;
    }
    // AgeableMob.aiStep: an age counts only for its subclasses (a tadpole
    // counts its own age up, a zombie's baby age never moves). `canAgeUp`:
    // a baby grows unless an age lock holds it; a breeding pause counts down.
    if m.alive() && super::finalize::ageable(m.species()) {
        if can_age_up(m) {
            let (bw, bh, _) = m.dims();
            // AgeableMob.setAge(getAge() + 1): the crossing is where a species'
            // ageBoundaryReached runs (a goat's and a hoglin's attack damage, a
            // sulfur cube's size), which the age write used to skip.
            let next = m.extra.age + 1;
            super::finalize::set_age(m, next, Some(w));
            // setAge at the age boundary: refreshDimensions.
            if m.extra.age >= 0 {
                m.fudge_position_after_size_change(w, bw, bh);
                if m.species() == Species::Villager {
                    super::villager_brain::age_boundary_reached(m, w, level, events);
                }
                // Turtle.ageBoundaryReached: a grown turtle drops a scute.
                if m.species() == Species::Turtle {
                    events.push(MobEvent::GiftLoot {
                        mob: m.core.id,
                        table: "minecraft:gameplay/turtle_grow",
                        at: [m.core.position.x, m.core.position.y, m.core.position.z],
                    });
                }
            }
        } else if m.extra.age > 0 {
            m.extra.age -= 1;
        }
    }
    if super::finalize::ageable(m.species()) {
        make_age_locked_particle(m, events);
    }
}

/// `LivingEntity.tick` after `aiStep`: the glide's tick count.
fn count_fall_fly_ticks(m: &mut Mob) {
    m.extra.fall_fly_ticks = if m.extra.fall_flying {
        m.extra.fall_fly_ticks + 1
    } else {
        0
    };
}

/// `LivingEntity.aiStep`: both flight effects discard accumulated fall before
/// travel, even when NoAI skips the server AI step.
fn reset_effect_fall_distance(m: &mut Mob) {
    if m.has_effect("minecraft:slow_falling") || m.has_effect("minecraft:levitation") {
        m.fall_distance = 0.0;
    }
}

/// LivingEntity.aiStep (and Mob/AgeableMob/Animal additions).
fn ai_step(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    pause_movement: bool,
) -> ControlFlow<AiPause> {
    if m.species() == Species::Parrot {
        super::parrot::ai_step(m, w, level.random(), events);
    }
    if m.species() == Species::Fox {
        super::fox::pre_ai_step(m);
    }
    // Blaze.aiStep slows the fall before super.aiStep(), so before travel.
    if m.species() == Species::Blaze {
        super::nether::blaze_ai_step(m);
    }
    // AbstractHorse.aiStep: the tail swishes now and then (moveTail).
    if super::equine::is_equine(m.species()) {
        super::equine::tail_tick(m);
    }
    // Monster.aiStep: updateNoActionTime (Raider: always +2).
    if is_monster(m.species())
        && (super::raider::is_raider(m.species()) || super::hostile::magic_value(m, w) > 0.5)
    {
        // A Java `int`: past `i32::MAX` it wraps, as there.
        m.ai.no_action_time = m.ai.no_action_time.wrapping_add(2);
    }
    if m.ai.no_jump_delay > 0 {
        m.ai.no_jump_delay -= 1;
    }
    drop_tiny_motion(m);
    m.ai.xxa *= 0.98;
    m.ai.zza *= 0.98;
    // LivingEntity.isImmobile, no serverAiStep or input: a stunned ravager, a rearing horse, a paused mob.
    let immobile = super::ai_pause::hold(m, w)
        || (m.species() == Species::Ravager && super::ravager::immobile(m))
        || super::equine::immobile(m)
        || m.species() == Species::Mannequin;
    if matches!(m.species(), Species::Piglin | Species::Hoglin) && m.alive() {
        super::piglin::before_goals(m, w, level.random(), events);
    }
    if m.alive() && !immobile {
        server_ai_step(m, w, level, events, pause_movement)?;
    } else {
        m.ai.jumping = false;
        m.ai.xxa = 0.0;
        m.ai.zza = 0.0;
    }
    ai_step_after_server_ai(m, w, level, events, pause_movement)
}

fn ai_step_after_server_ai(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    pause_movement: bool,
) -> ControlFlow<AiPause> {
    m.handle_jumping(w);
    let input = Vec3::new(
        f64::from(m.ai.xxa),
        f64::from(m.ai.yya),
        f64::from(m.ai.zza),
    );
    update_fall_flying(m, w, events);
    reset_effect_fall_distance(m);
    if super::equine::moved_by_client(m) {
        // LivingEntity.travelRidden: the rider's client moves it
        // (handleMoveVehicle), so the server only stops it.
        m.core.velocity = Vec3::ZERO;
    } else if !(m.species() == Species::Mannequin && m.extra.immovable) {
        // Mannequin.isEffectiveAi: an immovable one never travels.
        m.travel_until_pause(w, level, input, events, pause_movement)
            .map_break(|travel| AiPause::Movement(MovementPhase::Travel(travel)))?;
        // A fall's hurt (checkFallDamage) teleports at once.
        hurt_teleports(m, w, events);
    }
    ControlFlow::Continue(())
}
/// The end of `LivingEntity.aiStep`: a mob that water hurts (an enderman, a
/// blaze, a snow golem) takes 1 drowning damage in water or rain
/// (`isSensitiveToWater`, `isInWaterOrRain`). An enderman's teleport is part of
/// that hurt (`Enderman.hurtServer`), so it happens now, not next tick.
fn hurt_by_water(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) {
    if m.kind.flags.water_sensitive && (m.fluids.in_water || in_rain(m, w)) {
        m.damage(level, 1.0, Damage::of(DamageKind::Drown));
        hurt_teleports(m, w, events);
    }
}
/// A hurt the mob's own tick deals (`Entity.baseTick`, `tickEffects`, a
/// block's touch or a mod part's queued hurt, freezing, cramming), with the
/// teleport `Enderman.hurtServer` or `Shulker.hurtServer` makes inside it: a
/// second hurt of the same tick draws after the first one's teleport and sees
/// where it landed.
#[cfg(test)]
fn hurt(m: &mut Mob, w: &MobWorld, events: &mut Vec<MobEvent>, amount: f32, source: Damage) {
    m.damage(
        &mut crate::health::TestLevel::new(0).level(),
        amount,
        source,
    );
    hurt_teleports(m, w, events);
}
/// The teleport `Enderman.hurtServer` or `Shulker.hurtServer` makes inside a
/// hurt, after the hurt's sound; with or without AI.
fn hurt_teleports(m: &mut Mob, w: &MobWorld, events: &mut Vec<MobEvent>) {
    if m.has_protected_hurt() {
        return;
    }
    if m.species() == Species::Enderman && m.extra.counter2 > 0 {
        events.append(&mut m.outbox);
        super::enderman::run_pending_teleports(m, w, events);
    }
    if m.species() == Species::Shulker && m.extra.flag {
        events.append(&mut m.outbox);
        super::shulker::hurt_teleport(m, w, events);
    }
}
impl Mob {
    /// LivingEntity.isPushable (and the push it takes from `Entity.push(Entity)`):
    /// bats and shulkers are never moved by others, nor is a mob on a climbable
    /// block (`onClimbable`, cached by the last tick), nor a ridden horse
    /// (`AbstractHorse.isPushable` is `!isVehicle`).
    pub fn pushable(&self) -> bool {
        self.pushable_on(self.on_climbable)
    }

    fn pushable_on(&self, climbable: bool) -> bool {
        self.alive()
            && !matches!(self.species(), Species::Bat | Species::Shulker)
            && !climbable
            && (self.species() != Species::Creaking || super::creaking::can_move(self))
            && (self.species() != Species::Warden || !super::warden::digging_or_emerging(self))
            && !(super::equine::is_equine(self.species()) && super::equine::is_vehicle(self))
    }
}
/// LivingEntity.onClimbable for the pusher (Spider.onClimbable: climbing a wall).
fn on_climbable(m: &Mob, w: &MobWorld) -> bool {
    m.on_climbable(w)
}
/// `LivingEntity.aiStep`, with or without AI: a mob's motion below 0.003 on an
/// axis stops.
fn drop_tiny_motion(m: &mut Mob) {
    let v = m.core.velocity;
    m.core.velocity = Vec3::new(
        if v.x.abs() < 0.003 { 0.0 } else { v.x },
        if v.y.abs() < 0.003 { 0.0 } else { v.y },
        if v.z.abs() < 0.003 { 0.0 } else { v.z },
    );
}
/// LivingEntity.pushEntities: every pushable entity overlapping the box is
/// pushed apart from this one (`doPush(e)` = `e.push(this)`); pushes of other
/// mobs are `Push` events their tick picks up.
#[cfg(test)]
fn push_entities(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) {
    push_entities_until_hurt(m, w, level, events, false);
}

fn push_entities_until_hurt(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    can_pause: bool,
) -> Option<PushPhase> {
    m.on_climbable = on_climbable(m, w);
    if m.species() == Species::Bat {
        return None;
    }
    let bounds = m.bounds();
    // Selection (including the unmounted count) stays fixed across cramming hurt.
    let mut targets = super::world::take_push_targets();
    if let Some(p) = w.selected_player()
        // Entity.push: passengers of the same vehicle never push each other.
        && m.rider.is_none()
        && p.alive
        && !p.spectator
        && p.bounds.intersects(bounds)
    {
        targets.push((Who::Player, p.passenger, None));
    }
    for o in w.others_near(bounds) {
        if o.id != m.core.id && o.alive && o.pushable && o.bounds.intersects(bounds) {
            targets.push((Who::Mob(o.id), o.passenger, None));
        }
    }
    // EntitySelector.pushableBy(this): the teams' collision rules.
    let own = w.teams.of(Who::Mob(m.core.id));
    targets.retain(|(who, ..)| crate::scoreboard::pushable_by(own, w.teams.of(*who), true));
    // Cramming: a quarter of the ticks spent with `maxEntityCramming` or more
    // others around that are not riding anything hurts it by 6.
    let limit = w.max_entity_cramming;
    if limit > 0
        && targets.len() as i64 > i64::from(limit) - 1
        && m.random.next_int_bound(4).unwrap_or(1) == 0
        && targets.iter().filter(|t| !t.1).count() as i64 > i64::from(limit) - 1
    {
        m.damage(level, 6.0, Damage::of(DamageKind::Cramming));
        // The hurt's own teleport, inside it (#1697).
        hurt_teleports(m, w, events);
        if can_pause && m.hurt_needs_owner() {
            targets.retain_mut(|(who, _, join)| match who {
                Who::Mob(id) => {
                    *join = w
                        .live_mobs
                        .and_then(|mobs| mobs.find(*id))
                        .map(|mob| mob.core.join);
                    join.is_some()
                }
                Who::Player => w.selected_player_identity().is_some(),
            });
            return Some(PushPhase {
                targets,
                player_before_hurt: w.selected_player_identity(),
            });
        }
    }
    apply_entity_pushes(m, w, events, targets, false, None);
    None
}

fn apply_entity_pushes(
    m: &mut Mob,
    w: &MobWorld,
    events: &mut Vec<MobEvent>,
    targets: Vec<super::world::PushTarget>,
    resumed: bool,
    player_before_hurt: Option<([i32; 4], u32)>,
) {
    if resumed {
        m.on_climbable = on_climbable(m, w);
        if m.no_physics {
            super::world::give_push_targets(targets);
            return;
        }
    }
    let self_pushable = m.pushable() && !super::equine::is_vehicle(m);
    let root = root_vehicle(w, m.core.id, m.extra.mount);
    for &(who, _, join) in &targets {
        let (at, sleeping, same, pushable) = match who {
            Who::Player => {
                let Some(player) = w.selected_player() else {
                    continue;
                };
                let identity = w.selected_player_identity();
                if resumed && identity != player_before_hurt {
                    continue;
                }
                let same = identity
                    .is_some_and(|(_, id)| root_vehicle(w, id, player.riding_vehicle) == root);
                (
                    player.position,
                    player.sleeping,
                    same,
                    !player.remote && player.alive && !player.spectator,
                )
            }
            Who::Mob(id) => {
                let Some(peer) = w.seen(id).filter(|peer| !peer.removed) else {
                    continue;
                };
                let pushable = if let Some(join) = join {
                    let Some(live) = w
                        .live_mobs
                        .and_then(|mobs| mobs.find(id))
                        .filter(|mob| mob.core.join == join && !mob.removed && !mob.no_physics)
                    else {
                        continue;
                    };
                    live.pushable_on(on_climbable(live, w))
                } else {
                    peer.pushable
                };
                (
                    peer.position,
                    peer.sleeping,
                    root_vehicle(w, id, peer.vehicle) == root,
                    pushable && !peer.is_vehicle,
                )
            }
        };
        // Warden.doPush: touching it angers it, then the push itself.
        if m.species() == Species::Warden {
            super::warden::do_push(m, w, who, events);
        }
        // IronGolem.doPush: a monster that is not a creeper becomes its target
        // one time in 20, and the draw is made for those alone, then the push.
        if m.species() == Species::IronGolem
            && let Who::Mob(id) = who
            && w.seen(id).is_some_and(super::golem::golem_prey)
            && m.random.next_int_bound(20).unwrap_or(1) == 0
        {
            m.set_ai_target(w, Some(who));
        }
        // doPush calls the other living entity's push; sleeping vetoes both impulses.
        if sleeping {
            continue;
        }
        // Entity.push: passengers of the same vehicle (a rider and its mount
        // among them) never push each other.
        if same {
            continue;
        }
        // Entity.push(Entity) with `this` the other entity.
        let (mut xa, mut za) = (m.core.position.x - at.x, m.core.position.z - at.z);
        let mut dd = xa.abs().max(za.abs());
        if dd < f64::from(0.01_f32) {
            continue;
        }
        dd = dd.sqrt();
        xa /= dd;
        za /= dd;
        let pow = (1.0 / dd).min(1.0);
        xa *= pow;
        za *= pow;
        xa *= f64::from(0.05_f32);
        za *= f64::from(0.05_f32);
        // A guest's server-side push never reaches its client (ServerPlayer
        // motion is synced only when hurt): its client pushes it itself.
        if pushable {
            let velocity = [-xa, 0.0, -za];
            if let (Who::Mob(id), Some(join)) = (who, join) {
                events.push(MobEvent::PushJoined { id, join, velocity });
            } else {
                events.push(w.route_player_event(MobEvent::Push {
                    target: who,
                    velocity,
                }));
            }
        }
        if self_pushable {
            m.core.velocity = Vec3::new(
                m.core.velocity.x + xa,
                m.core.velocity.y,
                m.core.velocity.z + za,
            );
        }
    }
    super::world::give_push_targets(targets);
}
/// `Mob.aiStep` -> `Mob.burnUndead`: mobs in `minecraft:burn_in_daylight`
/// can burn in daylight even with `NoAI`.
fn burn_undead(m: &mut Mob, w: &MobWorld, events: &mut Vec<MobEvent>) {
    if w.entity_tag_bit(&m.kind, crate::items::EntityTypeTags::BURN_IN_DAYLIGHT)
        && m.alive()
        && sun_burn_tick(m, w)
    {
        if m.item_by_slot(m.sun_protection_slot()).is_some() {
            events.push(MobEvent::SunProtectionWear { mob: m.core.id });
        } else {
            m.ignite_for_ticks(160);
        }
    }
}
/// `Mob.isSunBurnTick`: whether the sun reaches a mob that burns in daylight this tick. On
/// `true` the caller applies the exposure, which may wear its protective equipment instead of
/// igniting it (`burn_undead`). A native mod answers here through `[[native.mixin]]`, where a
/// Java mod's mixin on `isSunBurnTick` spares one mob from the sun (#4678).
#[sunrise_mod_api_macros::replaceable]
fn sun_burn_tick(m: &mut Mob, w: &MobWorld) -> bool {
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

/// `Mob.serverAiStep`, which `ai_step` calls for a living mob that isn't immobile. With
/// `pause_movement`, it pauses on goal movement, live breeding birth, or a bee's own hurt
/// (`Break`), and the rest of the step resumes later without coming back through here. A native
/// mod takes the step here through `[[native.mixin]]`, where a Java mod's mixin on `serverAiStep`
/// skips it for a tick (#4678): a cancelling `HEAD` makes it return `Continue(())`, and `ai_step`
/// goes on as after the step.
#[sunrise_mod_api_macros::replaceable]
fn server_ai_step(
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

fn finish_server_ai_step_from(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    stage: Option<BrainStage>,
    pause_owner: bool,
    pause_birth: bool,
) -> ControlFlow<AiPause> {
    // A creaking looked at stands still: its navigation, move, look and jump
    // controls wait (CreakingPathNavigation and the Creaking*Control).
    let frozen = super::creaking::is_creaking(m) && !super::creaking::can_move(m);
    let animal_brain_active = m.species() == Species::Sniffer
        || m.species() == Species::HappyGhast && m.is_baby()
        || m.species() == Species::CopperGolem
        || m.species() == Species::Axolotl
        || m.species() == Species::Tadpole;
    if stage.is_none() {
        // The bee's navigation waits while it pollinates.
        if !frozen && !super::bee::pollinating(m) {
            m.nav_tick(w);
        }
        if pause_owner {
            if super::monster_brain::has_brain(m.species()) {
                super::monster_brain::ensure_brain(m);
            }
            if m.species() == Species::Villager {
                super::villager_brain::ensure_brain(m, w.game_time, w.day_time);
            }
            if animal_brain_active {
                super::animal_brain::ensure_brain(m);
            }
            if m.staged_parts.pending_behaviors.is_some() {
                return ControlFlow::Break(AiPause::RegisterBehaviors(BrainStage::BeforeBrain));
            }
        }
    }
    if !matches!(stage, Some(BrainStage::AfterVillagerBrain)) {
        if super::monster_brain::has_brain(m.species()) {
            // Breeze/Creaking.customServerAiStep: the brain, then updateActivity.
            super::monster_brain::tick(m, w, level, events);
        }
        if m.species() == Species::Villager {
            // Villager.customServerAiStep: the brain, then the raid sound roll.
            super::villager::tick_brain(m, w, level, events);
            if pause_owner && m.staged_parts.pending_behaviors.is_some() {
                return ControlFlow::Break(AiPause::RegisterBehaviors(
                    BrainStage::AfterVillagerBrain,
                ));
            }
        }
    }
    if m.species() == Species::Villager {
        if let Some(player) = super::villager::ext_mut(m).last_traded_player.take() {
            events.push(MobEvent::VillagerTrade {
                mob: m.core.id,
                player,
            });
        }
        let _ = m.random.next_int_bound(100);
    }
    // The Warden's and the animals' brains tick here, once per step (#6469, #6470): a staged
    // resume after the villager's brain is a villager's, so it never reaches them twice.
    if m.species() == Species::Warden {
        // Warden.customServerAiStep: the brain and its bookkeeping.
        super::warden::server_ai_step(m, w, level, events);
    }
    // Sniffer and HappyGhast.customServerAiStep: the brain (a happy ghast's
    // only while it is a ghastling), then updateActivity.
    if animal_brain_active
        && let Some((event, resume)) =
            super::animal_brain::tick_until_birth(m, w, level, events, pause_birth)
    {
        return ControlFlow::Break(AiPause::Breed(event, BreedingPhase::Brain(resume)));
    }
    server_ai_controls(m, w, level, events, frozen)
}

fn server_ai_controls(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    frozen: bool,
) -> ControlFlow<AiPause> {
    if m.species() == Species::Bee {
        return bee_server_ai_step(m, w, level, events, super::bee::ServerAiStage::Start)
            .map_break(AiPause::BeeDamage);
    }
    custom_server_ai_step(m, &mut Cx { w, level, events });
    tick_ai_controls(m, w, events, frozen);
    ControlFlow::Continue(())
}

/// A bee rejoins `Mob.serverAiStep` at the controls only after its own step is done.
fn bee_server_ai_step(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    stage: super::bee::ServerAiStage,
) -> ControlFlow<super::bee::ServerAiStage> {
    super::bee::server_ai_step(m, w, level, stage)?;
    tick_ai_controls(m, w, events, false);
    ControlFlow::Continue(())
}

fn tick_ai_controls(m: &mut Mob, w: &MobWorld, events: &mut Vec<MobEvent>, frozen: bool) {
    if frozen {
        m.ai.jumping = false;
        return;
    }
    if !super::axolotl::is_playing_dead(m) {
        m.move_control_tick(w, events);
        // BeeLookControl: still while angry.
        if !(m.species() == Species::Bee && super::bee::angry(m, w)) {
            m.look_control_tick();
        }
    }
    m.jump_control_tick();
}
/// `Armadillo.pickNextScuteDropTime`: 5 to 10 minutes.
pub(super) fn next_scute_time(m: &mut Mob) -> i32 {
    m.random.next_int_bound(20 * 60 * 5).unwrap_or(0) + 20 * 60 * 5
}
/// `Armadillo.customServerAiStep`: the scute timer keeps counting down and is
/// only reset once `shouldDropLoot` (not a baby, `mob_drops` on) lets it shed.
fn armadillo_server_ai_step(m: &mut Mob, mob_drops: bool, events: &mut Vec<MobEvent>) {
    if !m.alive() {
        return;
    }
    m.extra.egg_time -= 1;
    if m.extra.egg_time <= 0 && !m.is_baby() && mob_drops {
        let pitch = (m.random.next_float() - m.random.next_float()) * 0.2 + 1.0;
        events.push(MobEvent::ShedScute {
            mob: m.core.id,
            at: [m.core.position.x, m.core.position.y, m.core.position.z],
            pitch,
        });
        m.extra.egg_time = next_scute_time(m);
    }
}
fn custom_server_ai_step(m: &mut Mob, cx: &mut Cx) {
    match m.species() {
        Species::Rabbit => {
            let target = m.target_info(cx.w).map(|t| t.position);
            super::rabbit::server_ai_step(m, target)
        }
        Species::Cat | Species::Ocelot => super::tame::feline_server_ai_step(m),
        // Armadillo.customServerAiStep: the brain and its activity, then the scute.
        Species::Armadillo => {
            super::armadillo::server_ai_step(m, cx);
            armadillo_server_ai_step(m, cx.w.mob_drops, cx.events);
        }
        Species::Sheep => {}
        Species::Zombie
        | Species::Husk
        | Species::Drowned
        | Species::ZombieVillager
        | Species::Skeleton
        | Species::Stray
        | Species::Bogged
        | Species::Parched
        | Species::WitherSkeleton
        | Species::ZombifiedPiglin => undead::custom_server_ai_step(m, cx),
        Species::Vindicator => super::illager::vindicator_server_ai_step(m),
        Species::Enderman => super::enderman::custom_server_ai_step(m, cx),
        Species::Blaze => super::nether::blaze_server_ai_step(m, cx),
        Species::ElderGuardian => super::guardian::elder_server_ai_step(m, cx),
        Species::Wither if m.alive() => super::wither::custom_server_ai_step(m, cx.w, cx.events),
        // SpellcasterIllager.customServerAiStep.
        Species::Evoker | Species::Illusioner if m.extra.counter > 0 => m.extra.counter -= 1,
        Species::Bat => super::bat::server_ai_step(m, cx.w, cx.events),
        Species::Frog => super::frog::server_ai_step(m, cx.w),
        // Hoglin, Piglin and PiglinBrute.customServerAiStep: the brain, then updateActivity,
        // then (AbstractPiglin.customServerAiStep for both piglins) the zombification.
        Species::Piglin | Species::Hoglin => {
            super::piglin::brain_tick(m, cx.w, cx.level.random(), cx.events);
            super::piglin::brain_step(m, cx);
            super::piglin::zombification_tick(m, cx.w, cx.events);
        }
        Species::PiglinBrute => {
            super::piglin::brain_tick(m, cx.w, cx.level.random(), cx.events);
            super::piglin::zombification_tick(m, cx.w, cx.events);
        }
        Species::Zoglin => super::piglin::zoglin_step(m, cx),
        _ => {}
    }
}
fn species_ai_step(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) -> AiStage {
    if family(m.species()) == Family::Aquatic && aquatic::ai_step(m, w, level, events) {
        return AiStage::DolphinHop;
    }
    match m.species() {
        Species::Enderman => super::enderman::ai_step(m, w, events),
        // Endermite.aiStep: `counter` is the life; an endermite not required
        // to persist is discarded at 2400.
        Species::Endermite => super::hostile::endermite_lifetime(m),
        Species::Wolf => super::tame::ai_step(m, w, events),
        Species::Cat => super::tame::cat_ai_step(m, w, events),
        Species::IronGolem => super::golem::iron_ai_step(m, w),
        Species::Piglin | Species::PiglinBrute | Species::Hoglin => super::piglin::ai_step(m),
        Species::Zoglin if m.extra.anim_ticks > 0 => m.extra.anim_ticks -= 1,
        s if super::equine::is_equine(s) => super::equine::ai_step(m, w, events),
        Species::Phantom => super::phantom::flap_sound(m, events),
        Species::Warden => super::warden::ai_step(m, events),
        Species::Guardian | Species::ElderGuardian => super::guardian::ai_step(m, w, events),
        Species::Vex => super::vex::ai_step(m, w, level),
        Species::Ravager => super::ravager::ai_step(m, w, events),
        Species::Wither => super::wither::ai_step(m, w, level.random(), events),
        Species::Allay => super::allay::ai_step(m, w),
        Species::Bee => super::bee::ai_step(m, w),
        Species::PolarBear => super::polar_bear::ai_step(m, w),
        Species::Breeze => super::breeze::ai_step(m),
        Species::Sniffer => super::sniffer::ai_step(m, events),
        Species::HappyGhast => super::happy_ghast::ai_step(m, w),
        Species::Villager => super::villager::ai_step(m, w),
        Species::WanderingTrader => {
            super::villager::ai_step(m, w);
            super::trader::ai_step(m, w);
        }
        Species::Shulker => {
            super::shulker::tick(m, w, events);
            super::shulker::ai_step(m, w, level.random(), events);
        }
        Species::SnowGolem => super::golem::snow_ai_step(m, w, events),
        Species::CopperGolem => super::copper_golem::ai_step(m, w, events),
        Species::Slime | Species::MagmaCube => super::cube::ai_step(m, w, events),
        Species::SulfurCube => {
            super::cube::ai_step(m, w, events);
            super::sulfur_cube::ai_step(m, w, events);
        }
        Species::Nautilus | Species::ZombieNautilus => {
            super::nautilus::ai_step(m, w, level.random(), events)
        }
        Species::Chicken => farm::chicken_ai_step(m, w, events),
        Species::Parrot => super::parrot::calculate_flapping(m),
        Species::Armadillo => super::armadillo::tick(m),
        Species::Frog => super::frog::tick(m),
        Species::Goat => super::goat::tick(m),
        Species::Fox => super::fox::finish_ai_step(m, w, events),
        Species::Turtle => super::turtle::ai_step(m, w, events),
        Species::Sheep if m.extra.anim_ticks > 0 => {
            m.extra.anim_ticks -= 1;
        }
        _ => {}
    }
    AiStage::Finish
}
/// `Entity.checkDespawn` alone, for a mob outside the entity-ticking
/// chunks. Returns false when the mob is gone.
pub fn despawn_check(m: &mut Mob, w: &MobWorld) -> bool {
    if m.removed {
        return false;
    }
    if !check_despawn(m, w) {
        m.removed = true;
        return false;
    }
    true
}
/// `Mob.requiresCustomPersistence` and its overrides: a passenger or a leashed
/// mob, a raider in a raid, an enderman carrying a block, a tame nautilus, a
/// sulfur cube holding a block or let out of a bucket, a fish or axolotl let
/// out of a bucket and every tadpole (`AbstractFish`/`Axolotl`: `fromBucket()`).
/// The spawn caps do not count these mobs either (`NaturalSpawner.createState`).
pub fn requires_custom_persistence(m: &Mob) -> bool {
    super::riders::keeps_alive(m)
        || super::aquatic::from_bucket(m)
        || m.extra.leash.is_some()
        || super::raider::state(m).is_some_and(|s| s.raid_id.is_some())
        || m.species() == Species::Enderman && m.extra.carried.is_some()
        || super::nautilus::is_nautilus(m.species()) && m.extra.tame
        || m.species() == Species::SulfurCube
            && (super::sulfur_cube::has_body(m) || m.extra.scratch[3] != 0)
}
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
/// The ambient, hurt and death sounds of species that pick them by state
/// (`getHurtSound` / `getDeathSound` overrides); the type's otherwise.
/// `Goat.getAmbientSound`, `Goat.getHurtSound`, and `Goat.getDeathSound`
/// select the screaming voices from the goat's saved flag.
pub(super) fn inherited_voice_sounds(m: &Mob) -> [&'static str; 3] {
    match m.species() {
        Species::Goat if m.extra.screaming => [
            "entity.goat.screaming.ambient",
            "entity.goat.screaming.hurt",
            "entity.goat.screaming.death",
        ],
        Species::Nautilus | Species::ZombieNautilus => super::nautilus::sounds(m),
        Species::SulfurCube => super::sulfur_cube::sounds(m),
        Species::Armadillo => super::armadillo::sounds(m),
        // HappyGhast.getHurtSound and getDeathSound: the ghastling's by age.
        Species::HappyGhast => super::happy_ghast::sounds(m),
        // Panda.getAmbientSound.
        Species::Panda => {
            let ambient = if super::panda::is_aggressive(m) {
                "entity.panda.aggressive_ambient"
            } else if super::panda::is_worried(m) {
                "entity.panda.worried_ambient"
            } else {
                m.kind.sounds[0]
            };
            [ambient, m.kind.sounds[1], m.kind.sounds[2]]
        }
        // Horse.getAmbientSound, getHurtSound and getDeathSound by age.
        Species::Horse if m.is_baby() => [
            "entity.baby_horse.ambient",
            "entity.baby_horse.hurt",
            "entity.baby_horse.death",
        ],
        // Drowned, Guardian and ElderGuardian: the hurt and death sounds by
        // water or land.
        Species::Drowned if m.fluids.in_water => [
            "entity.drowned.ambient_water",
            "entity.drowned.hurt_water",
            "entity.drowned.death_water",
        ],
        Species::Guardian if !m.fluids.in_water => [
            m.kind.sounds[0],
            "entity.guardian.hurt_land",
            "entity.guardian.death_land",
        ],
        Species::ElderGuardian if !m.fluids.in_water => [
            m.kind.sounds[0],
            "entity.elder_guardian.hurt_land",
            "entity.elder_guardian.death_land",
        ],
        // Slime and MagmaCube.getHurtSound and getDeathSound: tiny ones.
        Species::Slime if m.extra.size <= 1 => [
            m.kind.sounds[0],
            "entity.slime.hurt_small",
            "entity.slime.death_small",
        ],
        Species::MagmaCube if m.extra.size <= 1 => [
            m.kind.sounds[0],
            "entity.magma_cube.hurt_small",
            "entity.magma_cube.death_small",
        ],
        // Shulker.getHurtSound: a closed shell.
        Species::Shulker if m.extra.counter == 0 => [
            m.kind.sounds[0],
            "entity.shulker.hurt_closed",
            m.kind.sounds[2],
        ],
        // Creaking.getHurtSound: bound to a heart it sways, unbound it hands
        // the blow to `Monster.getHurtSound`. `Monster`'s own sounds are the
        // hostile pair, which the giant keeps too.
        Species::Creaking => [
            m.kind.sounds[0],
            if super::creaking::heart_bound(m) {
                "entity.creaking.sway"
            } else {
                "entity.hostile.hurt"
            },
            m.kind.sounds[2],
        ],
        Species::Giant => [
            m.kind.sounds[0],
            "entity.hostile.hurt",
            "entity.hostile.death",
        ],
        // Turtle.getHurtSound and getDeathSound by age.
        Species::Turtle if m.is_baby() => [
            m.kind.sounds[0],
            "entity.turtle.hurt_baby",
            "entity.turtle.death_baby",
        ],
        // SkeletonHorse.getAmbientSound: its own under water.
        Species::SkeletonHorse if m.fluids.eye_in_water => [
            "entity.skeleton_horse.ambient_water",
            m.kind.sounds[1],
            m.kind.sounds[2],
        ],
        _ => m.kind.sounds,
    }
}
/// `Wolf.getSoundSet`: resolves `kind` (`ambient`, `death`, `growl`, `hurt`,
/// `pant`, `whine`, `step`) from the world's `minecraft:wolf_sound_variant` table.
pub(super) fn wolf_sound<'a>(
    m: &Mob,
    variants: Option<&'a super::variants::VariantTables>,
    kind: &str,
) -> Option<&'a str> {
    let variants = variants?;
    let r = m.wolf_sound_variant(&variants.wolf_sound)?;
    variants.wolf_sound.get(r)?.sound(m.is_baby(), kind)
}
/// `Pig.getSoundSet`: resolves `kind` (`ambient`, `hurt`, `death`, `step`, `eat`)
/// from the world's `minecraft:pig_sound_variant` table.
pub(super) fn pig_sound<'a>(
    m: &Mob,
    variants: Option<&'a super::variants::VariantTables>,
    kind: &str,
) -> Option<&'a str> {
    let variants = variants?;
    let r = m.pig_sound_variant(&variants.pig_sound)?;
    variants.pig_sound.get(r)?.sound(m.is_baby(), kind)
}
/// `Cow.getSoundSet`: resolves `kind` (`ambient`, `hurt`, `death`, `step`)
/// from the world's `minecraft:cow_sound_variant` table.
pub(super) fn cow_sound<'a>(
    m: &Mob,
    variants: Option<&'a super::variants::VariantTables>,
    kind: &str,
) -> Option<&'a str> {
    let variants = variants?;
    let r = m.cow_sound_variant(&variants.cow_sound)?;
    variants.cow_sound.get(r)?.sound(kind)
}
/// `Chicken.getSoundSet`: resolves `kind` (`ambient`, `hurt`, `death`, `step`)
/// from the world's `minecraft:chicken_sound_variant` table.
pub(super) fn chicken_sound<'a>(
    m: &Mob,
    variants: Option<&'a super::variants::VariantTables>,
    kind: &str,
) -> Option<&'a str> {
    let variants = variants?;
    let r = m.chicken_sound_variant(&variants.chicken_sound)?;
    variants.chicken_sound.get(r)?.sound(m.is_baby(), kind)
}
/// `Pig`/`Cow`/`Chicken.getSoundSet` for `kind` (`ambient`, `hurt`, `death`): the
/// sound variant every such mob holds, which `Mob::pig_sound_variant` and its
/// siblings resolve to the registry default when the mob stores none.
pub(super) fn farm_sound<'a>(
    m: &Mob,
    variants: Option<&'a super::variants::VariantTables>,
    kind: &str,
) -> Option<&'a str> {
    match m.species() {
        Species::Pig => pig_sound(m, variants, kind),
        Species::Cow => cow_sound(m, variants, kind),
        Species::Chicken => chicken_sound(m, variants, kind),
        _ => None,
    }
}
/// `Pig`/`Cow`/`Chicken.getAmbientSound` + `Mob.playAmbientSound` over the world's
/// sound-variant tables.
pub(super) fn play_farm_ambient(
    m: &mut Mob,
    variants: Option<&super::variants::VariantTables>,
    events: &mut Vec<MobEvent>,
) {
    if let Some(sound) = farm_sound(m, variants, "ambient") {
        m.voice_id(sound, events);
    }
}
/// `Wolf.getAmbientSound` + `Mob.playAmbientSound` over the world's sound-variant table.
pub(super) fn play_wolf_ambient(
    m: &mut Mob,
    variants: Option<&super::variants::VariantTables>,
    events: &mut Vec<MobEvent>,
) {
    let kind = if super::tame::angry(m) {
        "growl"
    } else if m.random.next_int_bound(3).unwrap_or(1) == 0 {
        if m.extra.tame && m.health < 20.0 {
            "whine"
        } else {
            "pant"
        }
    } else {
        "ambient"
    };
    if let Some(sound) = wolf_sound(m, variants, kind) {
        m.voice_id(sound, events);
    }
}
/// `Cat.getSoundSet`: resolves `kind` (`ambient`, `stray_ambient`, `hiss`,
/// `hurt`, `death`, `eat`, `beg_for_food`, `purr`, `purreow`) from the world's
/// `minecraft:cat_sound_variant` table.
pub fn cat_sound<'a>(
    m: &Mob,
    variants: Option<&'a super::variants::VariantTables>,
    kind: &str,
) -> Option<&'a str> {
    let variants = variants?;
    let r = m.cat_sound_variant(&variants.cat_sound)?;
    variants.cat_sound.get(r)?.sound(m.is_baby(), kind)
}
/// `Cat.getAmbientSound` + `Mob.playAmbientSound` over the world's sound-variant table.
pub(super) fn play_cat_ambient(
    m: &mut Mob,
    variants: Option<&super::variants::VariantTables>,
    events: &mut Vec<MobEvent>,
) {
    let kind = if m.extra.tame {
        if m.extra.in_love > 0 {
            "purr"
        } else if m.random.next_int_bound(4).unwrap_or(1) == 0 {
            "purreow"
        } else {
            "ambient"
        }
    } else {
        "stray_ambient"
    };
    if let Some(sound) = cat_sound(m, variants, kind) {
        m.voice_id(sound, events);
    }
}
/// `Animal.mobInteract` with its food in hand: an adult that can fall in
/// love does, a baby grows up by a tenth, and either plays its eating sound
/// (`Strider.mobInteract` plays its own afterwards). `None` when the animal
/// does not take the food; otherwise the sound to play, if any.
pub fn feed_animal(
    m: &mut Mob,
    level: &mut impl RandomSource,
    love_cause: Option<[i32; 4]>,
) -> Option<Option<(&'static str, f32, f32)>> {
    let sound = feed_animal_with_variants(m, level, love_cause, None)?;
    Some(sound.and_then(|(s, v, p)| match s {
        std::borrow::Cow::Borrowed(s) => Some((s, v, p)),
        std::borrow::Cow::Owned(_) => None,
    }))
}
/// [`feed_animal`] resolving registry-backed sound variants against `variants`.
pub fn feed_animal_with_variants(
    m: &mut Mob,
    level: &mut impl RandomSource,
    love_cause: Option<[i32; 4]>,
    variants: Option<&super::variants::VariantTables>,
) -> Option<Option<(std::borrow::Cow<'static, str>, f32, f32)>> {
    // Armadillo.mobInteract: a ball takes no food.
    if super::armadillo::scared(m) {
        return None;
    }
    if !takes_food(m) {
        return None;
    }
    if m.extra.age == 0 {
        m.extra.in_love = 600;
        m.extra.love_player = true;
        // Animal.setInLove: the player who fed it, for a fox baby to trust.
        m.extra.love_cause = love_cause;
    } else {
        // AgeableMob.ageUp(getSpeedUpSecondsWhenFeeding(-age), true): a tenth.
        let secs = ((-m.extra.age / 20) as f32 * 0.1) as i32;
        age_up(m, secs, true);
    }
    let mut sound = eating_sound_with_variants(m, level, variants);
    if m.species() == Species::Strider && !m.silent {
        let pitch = 1.0 + (m.random.next_float() - m.random.next_float()) * 0.2;
        sound = Some((std::borrow::Cow::Borrowed("entity.strider.eat"), 1.0, pitch));
    }
    Some(sound)
}
/// `AgeableMob.canAgeUp`: a baby that no age lock holds back. `SkeletonHorse.canAgeUp` and
/// `ZombieHorse.canAgeUp` are `false`: an undead foal never grows.
pub fn can_age_up(m: &Mob) -> bool {
    m.is_baby()
        && !m.extra.age_locked
        && !matches!(m.species(), Species::SkeletonHorse | Species::ZombieHorse)
}
/// `AgeableMob.canUseGoldenDandelion`: a golden dandelion in hand, a baby
/// whose particle timer has run out, and a type outside
/// `#minecraft:cannot_be_age_locked`.
pub fn can_use_golden_dandelion(
    item: &str,
    baby: bool,
    cooldown: i32,
    cannot_be_age_locked: bool,
) -> bool {
    item == "minecraft:golden_dandelion" && baby && cooldown == 0 && !cannot_be_age_locked
}
/// `AgeableMob.setAgeLockedData`: a golden dandelion flips the lock, puts the
/// age back to a baby's starting age (`getBabyStartAge`) and starts the
/// particle timer (40 ticks).
pub fn set_age_locked_data(m: &mut Mob) {
    m.extra.age_locked = !m.extra.age_locked;
    let start = super::finalize::baby_start_age(m.species());
    super::finalize::set_age(m, start, None);
    m.extra.age_lock_particle_timer = 40;
}
/// `AgeableMob.makeAgeLockedParticle`: while the golden dandelion's timer
/// runs, every other tick one pause (locked) or reset (unlocked) growth
/// particle rises above the mob (`sendParticles`, so the players are sent it).
pub fn make_age_locked_particle(m: &mut Mob, events: &mut Vec<MobEvent>) {
    if m.extra.age_lock_particle_timer <= 0 {
        return;
    }
    if m.extra.age_lock_particle_timer % 2 == 0 {
        let locked = m.extra.age_locked;
        let (w, h) = (f64::from(m.width()), f64::from(m.height()));
        let r = &mut m.random;
        // getRandomX(1.0), getRandomY(0.2) + getBbHeight() + 0.2F or 0, getRandomZ(1.0).
        let x = m.core.position.x + w * (2.0 * r.next_double() - 1.0);
        let y = m.core.position.y
            + h * ((2.0 * r.next_double() - 1.0) * 0.2)
            + h
            + if locked { f64::from(0.2_f32) } else { 0.0 };
        let z = m.core.position.z + w * (2.0 * r.next_double() - 1.0);
        events.push(MobEvent::LevelParticles {
            kind: if locked {
                "pause_mob_growth"
            } else {
                "reset_mob_growth"
            },
            at: [x, y, z],
            spread: [0.0; 3],
            speed: 0.0,
            count: 1,
        });
    }
    m.extra.age_lock_particle_timer -= 1;
}
/// `AgeableMob.ageUp(seconds, forced)`: both writes go through `setAge`, whose
/// crossing is where a species' `ageBoundaryReached` runs (a goat's and a
/// hoglin's attack damage, a sulfur cube's size); a field write skipped it.
pub fn age_up(m: &mut Mob, seconds: i32, forced: bool) {
    let age = m.extra.age;
    let grown = (age + seconds * 20).min(0);
    super::finalize::set_age(m, grown, None);
    if forced {
        m.extra.forced_age += grown - age;
        if m.extra.forced_age_timer == 0 {
            m.extra.forced_age_timer = 40;
        }
    }
    if m.extra.age == 0 {
        let forced_age = m.extra.forced_age;
        super::finalize::set_age(m, forced_age, None);
    }
}
/// `Animal.playEatingSound` (empty) and its overrides, as (sound, volume,
/// pitch); `level` is the level's random. Pigs and cats play their sound
/// variant's set.
pub fn eating_sound(
    m: &mut Mob,
    level: &mut impl RandomSource,
) -> Option<(&'static str, f32, f32)> {
    let (s, v, p) = eating_sound_with_variants(m, level, None)?;
    match s {
        std::borrow::Cow::Borrowed(s) => Some((s, v, p)),
        std::borrow::Cow::Owned(_) => None,
    }
}
/// [`eating_sound`] resolving registry-backed sound variants against `variants`.
pub fn eating_sound_with_variants(
    m: &mut Mob,
    level: &mut impl RandomSource,
    variants: Option<&super::variants::VariantTables>,
) -> Option<(std::borrow::Cow<'static, str>, f32, f32)> {
    use std::borrow::Cow;
    // Mth.randomBetween(level.getRandom(), 0.8, 1.2).
    let mut between = || level.next_float() * 0.4 + 0.8;
    let (sound, volume, pitch, entity_sound) = match m.species() {
        // makeSound: getSoundVolume, getVoicePitch.
        Species::Armadillo | Species::Pig | Species::SulfurCube => {
            let sound: Cow<'static, str> = match m.species() {
                Species::Armadillo => Cow::Borrowed("entity.armadillo.eat"),
                Species::Pig => pig_sound(m, variants, "eat")
                    .map(|s| Cow::Owned(s.to_owned()))
                    .unwrap_or(Cow::Borrowed("entity.pig.eat")),
                _ => Cow::Borrowed("entity.small_sulfur_cube.eat"),
            };
            let pitch = m.voice_pitch();
            (sound, sound_volume(m), pitch, true)
        }
        // playSound(sound, 1, 1).
        Species::Cat => {
            let sound = Cow::Owned(cat_sound(m, variants, "eat")?.to_owned());
            (sound, 1.0, 1.0, true)
        }
        Species::Fox => (Cow::Borrowed("entity.fox.eat"), 1.0, 1.0, true),
        // level().playSound(null, this, sound, NEUTRAL, volume, pitch).
        Species::Frog => (Cow::Borrowed("entity.frog.eat"), 2.0, 1.0, false),
        Species::Goat if m.extra.screaming => (
            Cow::Borrowed("entity.goat.screaming.eat"),
            1.0,
            between(),
            false,
        ),
        Species::Goat => (Cow::Borrowed("entity.goat.eat"), 1.0, between(), false),
        Species::Sniffer => (Cow::Borrowed("entity.sniffer.eat"), 1.0, between(), false),
        _ => return None,
    };
    // Entity.playSound is skipped for a silent entity.
    if entity_sound && m.silent {
        return None;
    }
    Some((sound, volume, pitch))
}
/// Whether `playEatingSound` binds the sound to the animal: the frog's, the
/// goat's and the sniffer's are `level().playSound(null, this, ..., NEUTRAL,
/// ...)`, the others `Entity.playSound` at its position.
pub fn eating_sound_is_bound(species: Species) -> bool {
    matches!(species, Species::Frog | Species::Goat | Species::Sniffer)
}
/// `LivingEntity.getSoundVolume`: a content type's declared `sounds.volume`, else its template's.
pub fn sound_volume(m: &Mob) -> f32 {
    if let Some(volume) = m.kind.sound_overrides.volume {
        return volume;
    }
    match m.species() {
        Species::Ghast => 5.0,
        Species::HappyGhast => super::happy_ghast::volume(m),
        Species::Warden => 4.0,
        Species::Slime | Species::MagmaCube | Species::SulfurCube => {
            0.4 * m.extra.size.max(1) as f32
        }
        Species::Bat => 0.1,
        Species::Squid
        | Species::GlowSquid
        | Species::Cow
        | Species::Mooshroom
        | Species::Bee
        | Species::Allay
        | Species::Wolf => 0.4,
        s if super::equine::is_equine(s) => 0.8,
        _ => 1.0,
    }
}
/// PathfinderMob.getWalkTargetValue (Animal and Monster overrides).
pub fn walk_target_value(m: &Mob, w: &MobWorld, p: [i32; 3]) -> f32 {
    let light = || w.brightness(p[0], p[1], p[2]) - 0.5;
    // Guardian.getWalkTargetValue: water first.
    if family(m.species()) == Family::Guardian && w.fluid(p[0], p[1], p[2]) == Fluid::Water {
        return 10.0 + light();
    }
    // HappyGhast.getWalkTargetValue: open air, best just above the ground.
    if m.species() == Species::HappyGhast {
        let air = |y: i32| w.facts.is_air(w.world.block(p[0], y, p[2]));
        return if !air(p[1]) {
            0.0
        } else if air(p[1] - 1) && !air(p[1] - 2) {
            10.0
        } else {
            5.0
        };
    }
    if m.species() == Species::Strider {
        return super::strider::walk_target_value(m, w, p);
    }
    if m.species() == Species::Turtle {
        return super::turtle::walk_target_value(m, w, p, light());
    }
    // Hoglin.getWalkTargetValue: nowhere near a repellent, crimson nylium best.
    if m.species() == Species::Hoglin {
        let near = m.extra.repellent.is_some_and(|r| {
            let d = |i: usize| i64::from(r[i] - p[i]);
            d(0) * d(0) + d(1) * d(1) + d(2) * d(2) < 64
        });
        return if near {
            -1.0
        } else if w.block_name(p[0], p[1] - 1, p[2]) == "minecraft:crimson_nylium" {
            10.0
        } else {
            0.0
        };
    }
    // Bee.getWalkTargetValue: any air block.
    if m.species() == Species::Bee {
        return if w.facts.is_air(w.world.block(p[0], p[1], p[2])) {
            10.0
        } else {
            0.0
        };
    }
    // AbstractNautilus, Axolotl and Creaking.getWalkTargetValue: everywhere alike.
    if matches!(
        m.species(),
        Species::Nautilus | Species::ZombieNautilus | Species::Axolotl | Species::Creaking
    ) {
        return 0.0;
    }
    // Silverfish.getWalkTargetValue: a block sitting on an infested host is
    // the best place to walk to, so it goes back into the stone.
    if m.species() == Species::Silverfish
        && super::hostile::is_infested_host(w.block_name(p[0], p[1] - 1, p[2]))
    {
        return 10.0;
    }
    // Enderman.getWalkTargetValue, Pillager's and Warden's: every position scores
    // the same, so their strolls pick one of the ten at random.
    if matches!(
        m.species(),
        Species::Enderman | Species::Pillager | Species::Warden
    ) {
        return 0.0;
    }
    if m.hostile()
        && !matches!(
            m.species(),
            Species::Slime | Species::MagmaCube | Species::Ghast | Species::Phantom
        )
    {
        return -light();
    }
    // MushroomCow.getWalkTargetValue replaces Animal's: mycelium is the best
    // ground and any other is scored by the light, grass or not.
    if m.species() == Species::Mooshroom {
        return if w.block_name(p[0], p[1] - 1, p[2]) == "minecraft:mycelium" {
            10.0
        } else {
            light()
        };
    }
    if m.kind.flags.animal {
        if w.block_name(p[0], p[1] - 1, p[2]) == "minecraft:grass_block" {
            return 10.0;
        }
        return light();
    }
    0.0
}
/// Species damage filters (LivingEntity.hurtServer overrides).
pub fn accepts_damage(
    m: &mut Mob,
    source: &Damage,
    _amount: f32,
    attack: &crate::health::Attack,
) -> bool {
    match m.species() {
        Species::Breeze => super::breeze::accepts_damage(m, source),
        Species::Allay => !attack
            .player_uuid
            .is_some_and(|uuid| super::allay::is_liked_player(m, source.attacker, uuid)),
        Species::Wither => super::wither::accepts(m, source, attack, false),
        Species::Warden => super::warden::accepts_damage(m, source),
        Species::Shulker => super::shulker::accepts(m, source, attack),
        // Bat.hurtServer: a hit wakes it.
        Species::Bat => {
            super::bat::hurt(m);
            true
        }
        Species::Bee => {
            super::bee::hurt(m);
            true
        }
        // Wolf.hurtServer, Parrot.hurtServer: a hit it isn't invulnerable to
        // stands it up before LivingEntity.hurtServer, even one the hurt
        // frames then turn away.
        Species::Wolf | Species::Parrot => {
            super::tame::stand_when_hurt(m);
            true
        }
        // Panda.hurtServer: up first, whatever the damage.
        Species::Panda => {
            super::panda::hurt(m);
            true
        }
        Species::Silverfish => {
            super::hostile::silverfish_hurt(m, source);
            true
        }
        Species::Enderman => super::enderman::on_damage(m, source),
        Species::WitherSkeleton | Species::Blaze | Species::MagmaCube | Species::Strider
            if source.is_fire() =>
        {
            false
        }
        _ => true,
    }
}
/// Reactions after taking damage (sounds, anger).
pub fn after_hurt(m: &mut Mob, source: &Damage) {
    match m.species() {
        Species::Armadillo => super::armadillo::after_hurt(m, source),
        Species::Nautilus | Species::ZombieNautilus => super::nautilus::after_hurt(m, source),
        Species::Zombie
        | Species::Husk
        | Species::Drowned
        | Species::ZombieVillager
        | Species::ZombifiedPiglin => super::undead::after_hurt(m, source),
        // PiglinAi.wasHurtBy: drop what is being admired, no admiring for
        // a while after a player's hit, and anger.
        Species::Piglin if source.attacker == Some(Who::Player) => {
            super::piglin::stop_admiring(m);
            m.extra.egg_time = 400;
            super::piglin::set_angry_at(m, 600);
        }
        _ => {}
    }
}
/// Mob.doHurtTarget: attack damage (+ species extras) to the target.
pub use super::combat::do_hurt_target;
/// Mob.ate: `gameEvent(GameEvent.EAT)`, then (Sheep.ate) the wool grows back and a baby
/// grows.
pub fn ate(m: &mut Mob, events: &mut Vec<MobEvent>) {
    events.push(MobEvent::GameEvent {
        event: "minecraft:eat",
        at: [m.core.position.x, m.core.position.y, m.core.position.z],
        source: m.core.id,
        state: sunrise_world::registry::BlockStateId(0),
    });
    if m.species() == Species::Sheep {
        m.extra.sheared = false;
        // Sheep.ate: only a baby `canAgeUp` (no age lock holds it) grows.
        if can_age_up(m) {
            // AgeableMob.ageUp(60)
            age_up(m, 60, false);
        }
    }
}
/// `NeutralMob.playerDied` for a mob that is neutral: the anger at the
/// player who died ends. The caller checks `forgive_dead_players`.
pub fn forgives_dead_player(m: &Mob) -> bool {
    match m.species() {
        Species::Bee => super::bee::get(m).and_then(|bee| bee.angry_at) == Some(Who::Player),
        Species::PolarBear => m.extra.flag2,
        Species::Enderman | Species::ZombifiedPiglin => m.ai.target == Some(Who::Player),
        _ => m.extra.angry_at == Some(Who::Player),
    }
}

/// Apply forgiveness after the caller has dispatched the target change. Anger
/// bookkeeping still occurs if a listener cancels the target change.
pub fn forgive_dead_player_with_change(m: &mut Mob, change: super::TargetChange) {
    if !forgives_dead_player(m) {
        return;
    }
    let previous = m.ai.target;
    forgive_dead_player(m);
    match change {
        super::TargetChange::Keep => m.ai.target = previous,
        super::TargetChange::Set(target) => m.set_target(target),
    }
}

pub fn forgive_dead_player(m: &mut Mob) {
    match m.species() {
        Species::Bee => super::bee::forgive_dead_player(m),
        Species::PolarBear => super::polar_bear::forgive_dead_player(m),
        // The enderman's and zombified piglin's persistent anger is the
        // target they hold (the stare goal, the hurt-by path): vanilla's
        // `NeutralMob.playerDied` ends it through `stopBeingAngry` when it
        // is the player who died, the last hurt by with it.
        Species::Enderman | Species::ZombifiedPiglin => {
            if m.ai.target == Some(Who::Player) {
                m.ai.forget_hurt_by(m.age as i32);
                m.ai.target = None;
            }
        }
        // The iron golem keeps its anger's target as a wolf does
        // (`tame::update_persistent_anger`): `playerDied` ends the anger at
        // that player whether or not it is the golem's target now.
        _ => super::tame::forgive_dead_player(m),
    }
}
/// Run the effect pass without pausing for a damage owner, for the effect tests.
/// A hurt it deals leaves its teleport pending.
#[cfg(any(test, feature = "test-support"))]
pub fn tick_effects(
    m: &mut Mob,
    context: &LoopContext,
    level: &mut DamageLevel<'_>,
    mods: Option<&dyn super::ModEffectTicks>,
) {
    tick_effects_hurting(m, context, level, mods, &mut |_| {});
}

#[cfg(any(test, feature = "test-support"))]
fn tick_effects_hurting(
    m: &mut Mob,
    context: &LoopContext,
    level: &mut DamageLevel<'_>,
    mods: Option<&dyn super::ModEffectTicks>,
    after_effect: &mut dyn FnMut(&mut Mob),
) {
    let pass = EffectPass::new(m);
    tick_effects_until_hurt(m, context, level, mods, after_effect, false, pass);
}

#[derive(Debug)]
struct EffectPass {
    index: usize,
    end: usize,
    max_absorption: f32,
    interrupted: Option<SuspendedEffect>,
    stop_after_current: bool,
}

impl EffectPass {
    fn new(m: &Mob) -> Self {
        Self {
            index: 0,
            end: m.extra.effects.len(),
            max_absorption: super::armor::max_absorption(m),
            interrupted: None,
            stop_after_current: false,
        }
    }

    fn suspend(mut self, m: &mut Mob, i: usize, end: usize, mut tick: EffectTick) -> Self {
        let effects = &mut m.extra.effects;
        // Removing the active effect does not stop its in-flight tickServer.
        // Keep the expiry inputs in case there is no longer a live row to finish.
        if let Some(active) = effects.get(i).filter(|e| e.id == tick.effect) {
            tick.detached_expiry = active.registry_index.and_then(|index| {
                if tick.expired {
                    return Some((index, active.amplifier));
                }
                if active.duration != 1 {
                    return None;
                }
                match m.extra.effect_chains.iter().find(|e| e.id == active.id) {
                    Some(hidden) if hidden.duration == -1 || hidden.duration > 1 => None,
                    Some(hidden) => Some((index, hidden.amplifier)),
                    None => Some((index, active.amplifier)),
                }
            });
        }
        // A stamp belongs to the instance, not the index where the vector stores it.
        for (index, effect) in effects.iter_mut().enumerate() {
            effect.pass_slot = index + 1;
        }
        self.index = i;
        self.end = end;
        self.interrupted = Some(SuspendedEffect {
            instance: (i < effects.len()).then_some(i + 1),
            instances: effects.len(),
            revision: m.extra.effects_revision,
            tick,
        });
        self
    }
}

#[derive(Debug)]
struct SuspendedEffect {
    instance: Option<usize>,
    instances: usize,
    revision: u64,
    tick: EffectTick,
}

#[derive(Debug)]
struct EffectTick {
    effect: &'static str,
    expired: bool,
    changes: std::vec::IntoIter<super::MobEffectAction>,
    detached_expiry: Option<(usize, i32)>,
}
/// `LivingEntity.tickEffects`: each active effect's `MobEffectInstance.tickServer`.
/// `after_effect` runs after each effect's tick, before its countdown, so a
/// hurt the tick dealt finishes there: `Enderman.hurtServer` teleports inside
/// the hurt, before the next effect's hurt draws (#1608).
fn tick_effects_until_hurt(
    m: &mut Mob,
    context: &LoopContext,
    level: &mut DamageLevel<'_>,
    mods: Option<&dyn super::ModEffectTicks>,
    after_effect: &mut dyn FnMut(&mut Mob),
    pause_hurt: bool,
    mut pass: EffectPass,
) -> Option<EffectPass> {
    // LivingEntity.tickEffects ticks each active effect with the mob's list
    // still in place: the damage a Poison or Wither tick deals reads the
    // list it finds (Resistance softens the hit, Infested spawns silverfish,
    // a totem adds its effects to it). An effect a tick appends ticks from
    // the next tick on.
    let mut first = pass.end;
    // Finish expiry before the next callback reads the holder. A cancelled expiry
    // keeps even a zero-duration instance; hidden promotion happens before this.
    let finish_expiry = |m: &mut Mob, registered: Option<(usize, i32)>, remove: Option<&str>| {
        let mut cancel = false;
        if let (Some(mods), Some((index, amplifier))) = (mods, registered) {
            mods.effect_expired(m.core.id, index, amplifier, &mut cancel);
        }
        // NeoForge posts Expired before iterator.remove(), even if removal
        // will fail because a callback already invalidated the iterator.
        if let Some(id) = remove.filter(|_| !cancel) {
            m.retain_effects(|effect| effect.id != id);
            true
        } else {
            false
        }
    };
    let mut i = pass.index;
    while pass.interrupted.is_some() || (i < m.extra.effects.len() && i < first) {
        let tick = if let Some(SuspendedEffect {
            instance,
            instances,
            revision,
            tick,
        }) = pass.interrupted.take()
        {
            let effects = &m.extra.effects;
            // LivingEntity catches the iterator's concurrent-modification exception.
            // The interrupted instance finishes first, but a structurally edited list
            // is not advanced. An in-place update does not invalidate the iterator.
            pass.stop_after_current |= m.extra.effects_revision != revision
                || effects.len() != instances
                || effects
                    .iter()
                    .enumerate()
                    .any(|(index, effect)| effect.pass_slot != index + 1);
            i = instance
                .and_then(|slot| effects.iter().position(|effect| effect.pass_slot == slot))
                .unwrap_or(effects.len());
            tick
        } else {
            let (effect, amp) = (m.extra.effects[i].id, m.extra.effects[i].amplifier);
            // MobEffectInstance.tickServer: an infinite (-1) effect times its
            // ticks by the mob's tickCount and never counts down.
            let infinite = m.extra.effects[i].duration == -1;
            // MobEffectInstance.tickServer: without remaining duration the instance
            // ticks nothing; resolve its expiry before the next instance.
            if !infinite && m.extra.effects[i].duration <= 0 {
                let registered = m.extra.effects[i].registry_index.map(|index| (index, amp));
                if finish_expiry(m, registered, Some(effect)) {
                    first -= 1;
                } else {
                    i += 1;
                }
                continue;
            }
            let count = if infinite {
                m.age as i32
            } else {
                m.extra.effects[i].duration
            };
            let interval = |base: i32| base.wrapping_shr(amp as u32).max(1);
            // A refused mod effect expires before the next effect ticks.
            let mut expired = false;
            let mut changes = Vec::new();
            match effect {
                "minecraft:poison"
                    if count % interval(25) == 0 && !m.kind.flags.undead && m.health > 1.0 =>
                {
                    m.damage(level, 1.0, Damage::of(DamageKind::Magic));
                }
                "minecraft:wither" if count % interval(40) == 0 => {
                    // WitherMobEffect.applyEffectTick: damageSources().wither().
                    m.damage(level, 1.0, Damage::of(DamageKind::Wither));
                }
                // InstantenousMobEffect: applied on every tick it has time left
                // (`/effect give` keeps the effect listed for its few ticks; the hit
                // frames let a harming one through once).
                "minecraft:instant_damage" | "minecraft:instant_health" if count >= 1 => {
                    m.apply_heal_or_harm(
                        context,
                        level,
                        effect == "minecraft:instant_damage",
                        m.kind.flags.undead,
                        amp,
                        1.0,
                    );
                }
                "minecraft:regeneration"
                    if count % interval(50) == 0 && !m.kind.flags.undead && m.alive() =>
                {
                    m.heal(context, &|| level.reads(), 1.0);
                }
                // AbsorptionMobEffect.applyEffectTick (asked on every tick): false
                // once the absorption is used up, so tickServer drops the effect
                // before it counts down.
                "minecraft:absorption" if m.absorption <= 0.0 => {
                    expired = true;
                }
                id if sunrise_game_data::potions::is_mod_effect(id) => {
                    if let Some(mods) = mods
                        && let Some(index) = m.extra.effects[i].registry_index
                    {
                        let tick = mods.tick_mod_effect(index, m, count, amp);
                        expired = !tick.keep;
                        changes = tick.actions;
                    }
                }
                _ => {}
            }
            after_effect(m);
            let tick = EffectTick {
                effect,
                expired,
                changes: changes.into_iter(),
                detached_expiry: None,
            };
            if pause_hurt && m.hurt_needs_owner() {
                return Some(pass.suspend(m, i, first, tick));
            }
            tick
        };
        let EffectTick {
            effect,
            expired,
            mut changes,
            detached_expiry,
        } = tick;
        while let Some(change) = changes.next() {
            match change {
                super::MobEffectAction::Heal(amount) => m.heal(context, &|| level.reads(), amount),
                super::MobEffectAction::Hurt(kind, amount) => {
                    m.damage(level, amount, Damage::of(kind));
                    after_effect(m);
                    if pause_hurt && m.hurt_needs_owner() {
                        return Some(pass.suspend(
                            m,
                            i,
                            first,
                            EffectTick {
                                effect,
                                expired,
                                changes,
                                detached_expiry,
                            },
                        ));
                    }
                }
            }
        }
        if m.extra.effects.get(i).is_some_and(|e| e.id == effect) {
            if !expired {
                if let Some(hidden) = m.extra.effect_chains.iter_mut().find(|e| e.id == effect) {
                    hidden.tick_down();
                }
                if m.extra.effects[i].duration != -1 {
                    m.extra.effects[i].duration -= 1;
                }
            } else if !pass.stop_after_current {
                m.extra.effects[i].duration = 0;
            }
            if !expired
                && m.extra.effects[i].duration == 0
                && let Some(chain) = m.extra.effect_chains.iter().position(|e| e.id == effect)
            {
                let mut hidden = m.extra.effect_chains.remove(chain);
                if effect == "minecraft:absorption" {
                    m.absorption = m.absorption.min(4.0 * (hidden.amplifier + 1) as f32);
                }
                m.extra.effects[i].update_from_instance(&hidden);
                // `tickServer`'s onExpire: `onEffectUpdated(instance, true, null)`,
                // the modifiers of the amplifier that is active now.
                let def = m.extra.effects[i]
                    .registry_index
                    .and_then(sunrise_game_data::potions::effect_by_index);
                m.set_effect_modifiers(effect, def, Some(hidden.amplifier));
                m.extra.ambient_effects.retain(|e| *e != effect);
                if hidden.ambient {
                    m.extra.ambient_effects.push(effect);
                }
                m.extra.hidden_effects.retain(|e| *e != effect);
                if !hidden.visible {
                    m.extra.hidden_effects.push(effect);
                }
                if let Some(next) = hidden.hidden.take() {
                    m.extra.effect_chains.push(*next);
                }
                m.effects_dirty = true;
            }
        }
        let removed = if let Some(active) = m.extra.effects.get(i).filter(|e| e.id == effect) {
            if expired || (active.duration <= 0 && active.duration != -1) {
                let registered = active.registry_index.map(|index| (index, active.amplifier));
                finish_expiry(m, registered, (!pass.stop_after_current).then_some(effect))
            } else {
                // LivingEntity.tickEffects refreshes a surviving effect every 600 ticks.
                m.effects_dirty |= active.duration > 0 && active.duration % 600 == 0;
                false
            }
        } else {
            finish_expiry(m, detached_expiry, None)
        };
        if removed {
            // Removal shifts the next original effect into this slot. Shrink the
            // original-pass boundary too, so newly appended effects still wait.
            first -= 1;
        } else {
            i += 1;
        }
        if pass.stop_after_current {
            break;
        }
    }
    if m.effects_dirty {
        let invisible = m.has_effect("minecraft:invisibility");
        m.needs_sync |= m.invisible != invisible;
        m.invisible = invisible;
        m.effects_dirty = false;
    }

    let max_absorption = super::armor::max_absorption(m);
    if max_absorption != pass.max_absorption {
        m.absorption = m.absorption.min(max_absorption);
    }
    None
}

/// `Entity.getMovementEmission` is not NONE: only a shulker moves without
/// emitting anything at all, neither events nor sounds.
pub fn emits_movement(m: &Mob) -> bool {
    !matches!(m.species(), Species::Shulker)
}
/// `Entity.getMovementEmission` includes sounds (`MovementEmission.ALL`): a
/// silverfish, an endermite, a bat, a squid and a glow squid, a guardian, an
/// elder guardian and a breeze answer `EVENTS`, which keeps their footfalls and
/// swim strokes quiet while `Entity.vibrationAndSoundEffectsFromBlock` still
/// sends the step game event. Every other type is `ALL`.
pub fn movement_sounds(m: &Mob) -> bool {
    !matches!(
        m.species(),
        Species::Silverfish
            | Species::Endermite
            | Species::Bat
            | Species::Squid
            | Species::GlowSquid
            | Species::Guardian
            | Species::ElderGuardian
            | Species::Breeze
    )
}
/// `getSwimSound`. A skeleton horse's own override counts the steps it takes
/// through the water, so it needs the mob, not just its species.
pub fn swim_sound(m: &mut Mob) -> &'static str {
    if m.species() == Species::SkeletonHorse {
        return super::equine::skeleton_horse_swim_sound(m);
    }
    match m.species() {
        Species::Drowned => "entity.drowned.swim",
        Species::Axolotl => "entity.axolotl.swim",
        Species::Dolphin => "entity.dolphin.swim",
        Species::Cod
        | Species::Salmon
        | Species::TropicalFish
        | Species::Pufferfish
        | Species::Tadpole => "entity.fish.swim",
        Species::Nautilus if m.is_baby() => "entity.baby_nautilus.swim",
        Species::Nautilus => "entity.nautilus.swim",
        Species::ZombieNautilus => "entity.zombie_nautilus.swim",
        Species::Turtle => "entity.turtle.swim",
        // Monster.getSwimSound, and Hoglin's own override of it.
        s if s == Species::Hoglin || is_monster(s) => "entity.hostile.swim",
        _ => "entity.generic.swim",
    }
}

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
