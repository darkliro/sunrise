use super::*;

#[derive(Clone, Debug, Default)]
pub struct Ai {
    /// `Mob.homePosition` and `homeRadius`: where a restricted mob stays
    /// (a lead's holder, a happy ghast's float area).
    pub home: Option<([i32; 3], i32)>,
    /// Mob keeps homePosition even when clearHome makes homeRadius -1.
    /// Active homes still use `home`; this only retains its hidden position.
    pub(crate) last_home_position: [i32; 3],
    pub goals: GoalSelector,
    pub targets: GoalSelector,
    pub nav: Navigation,
    pub(crate) navigation_redirect: Option<Box<super::nav::Redirect>>,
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
    pub(crate) temperature: InsideTemperature,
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
    pub(crate) phase: BreedingPhase,
}

#[derive(Debug)]
pub(crate) enum BreedingPhase {
    Goal(super::goals::GoalBreed),
    Brain(super::animal_brain::BrainBreed),
}

#[derive(Debug)]
pub struct DamageResume {
    pub(crate) join: crate::join_seq::JoinSeq,
    pub(crate) tail: DamageTail,
}

#[derive(Debug)]
pub(crate) enum DamageTail {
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
pub(crate) enum AiStage {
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
pub(crate) struct PushPhase {
    pub(crate) targets: Vec<super::world::PushTarget>,
    pub(crate) player_before_hurt: Option<([i32; 4], u32)>,
}

#[derive(Debug)]
pub(crate) enum BaseStage {
    AfterBurn,
    AfterVoid,
    Air,
    Effects,
    EffectCountdown(EffectPass),
    Finish,
}

pub(crate) enum AiPause {
    Movement(MovementPhase),
    Breed(Box<MobEvent>, BreedingPhase),
    BeeDamage(super::bee::ServerAiStage),
    RegisterBehaviors(BrainStage),
}

pub(crate) fn goal_pause_to_ai(phase: SelectorPhase, pause: super::goals::GoalPause) -> AiPause {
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
pub(crate) enum SelectorPhase {
    Targets,
    Goals,
}

#[derive(Debug)]
pub(crate) enum MovementPhase {
    Goal(SelectorPhase, super::goals::GoalMovementPause),
    Travel(super::living::TravelPause),
}

/// A suspended move and the tick state needed once the move finishes.
#[derive(Debug)]
pub struct MobMovement {
    pub(crate) phase: MovementPhase,
}

pub(crate) fn pause_movement(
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
    pub(crate) join: crate::join_seq::JoinSeq,
    pub(crate) damage: AirDamage,
}

/// What a mob that runs out of air takes, and how it shows.
#[derive(Clone, Copy, Debug)]
pub(crate) enum AirDamage {
    /// `LivingEntity.baseTick`: drowning, with bubbles and a teleport after the hurt.
    Generic,
    /// `WaterAnimal.handleAirSupply`: drowning, without bubbles.
    Drown,
    /// `Axolotl` and `Nautilus.handleAirSupply`: drying out.
    DryOut,
}
