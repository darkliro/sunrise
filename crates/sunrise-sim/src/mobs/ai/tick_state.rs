use super::block_walk::start_block_walk;
use super::*;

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
pub(crate) fn resume_after_damage(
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
pub(crate) fn resume_after_stab(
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
pub(crate) fn resume_after_register_behaviors(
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
pub(crate) fn resume_after_equipment(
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
pub(crate) fn resume_after_drink(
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

pub(crate) fn ai_and_finish_tick(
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
pub(crate) fn resume_after_birth(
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
pub(crate) fn resume_after_inside_effects(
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
pub(crate) fn resume_movement(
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
pub(crate) fn walk_and_freeze(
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
