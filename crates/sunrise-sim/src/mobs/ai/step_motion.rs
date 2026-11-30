use super::*;

/// `Animal.aiStep`: age-based love clearing and countdown, following the age step.
/// Both the normal and NoAI paths run it after the age step.
pub(crate) fn animal_step(m: &mut Mob, events: &mut Vec<MobEvent>) {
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
pub(crate) fn ageable_step(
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
pub(crate) fn count_fall_fly_ticks(m: &mut Mob) {
    m.extra.fall_fly_ticks = if m.extra.fall_flying {
        m.extra.fall_fly_ticks + 1
    } else {
        0
    };
}

/// `LivingEntity.aiStep`: both flight effects discard accumulated fall before
/// travel, even when NoAI skips the server AI step.
pub(crate) fn reset_effect_fall_distance(m: &mut Mob) {
    if m.has_effect("minecraft:slow_falling") || m.has_effect("minecraft:levitation") {
        m.fall_distance = 0.0;
    }
}

/// LivingEntity.aiStep (and Mob/AgeableMob/Animal additions).
pub(crate) fn ai_step(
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

pub(crate) fn ai_step_after_server_ai(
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
pub(crate) fn hurt_by_water(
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
pub(crate) fn hurt(
    m: &mut Mob,
    w: &MobWorld,
    events: &mut Vec<MobEvent>,
    amount: f32,
    source: Damage,
) {
    m.damage(
        &mut crate::health::TestLevel::new(0).level(),
        amount,
        source,
    );
    hurt_teleports(m, w, events);
}

/// The teleport `Enderman.hurtServer` or `Shulker.hurtServer` makes inside a
/// hurt, after the hurt's sound; with or without AI.
pub(crate) fn hurt_teleports(m: &mut Mob, w: &MobWorld, events: &mut Vec<MobEvent>) {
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

    pub(crate) fn pushable_on(&self, climbable: bool) -> bool {
        self.alive()
            && !matches!(self.species(), Species::Bat | Species::Shulker)
            && !climbable
            && (self.species() != Species::Creaking || super::creaking::can_move(self))
            && (self.species() != Species::Warden || !super::warden::digging_or_emerging(self))
            && !(super::equine::is_equine(self.species()) && super::equine::is_vehicle(self))
    }
}

/// LivingEntity.onClimbable for the pusher (Spider.onClimbable: climbing a wall).
pub(crate) fn on_climbable(m: &Mob, w: &MobWorld) -> bool {
    m.on_climbable(w)
}

/// `LivingEntity.aiStep`, with or without AI: a mob's motion below 0.003 on an
/// axis stops.
pub(crate) fn drop_tiny_motion(m: &mut Mob) {
    let v = m.core.velocity;
    m.core.velocity = Vec3::new(
        if v.x.abs() < 0.003 { 0.0 } else { v.x },
        if v.y.abs() < 0.003 { 0.0 } else { v.y },
        if v.z.abs() < 0.003 { 0.0 } else { v.z },
    );
}
