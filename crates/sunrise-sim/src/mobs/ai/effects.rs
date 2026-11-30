use super::*;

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
pub(crate) fn tick_effects_hurting(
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
pub(crate) struct EffectPass {
    index: usize,
    end: usize,
    max_absorption: f32,
    interrupted: Option<SuspendedEffect>,
    stop_after_current: bool,
}

impl EffectPass {
    pub(crate) fn new(m: &Mob) -> Self {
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
pub(crate) struct SuspendedEffect {
    instance: Option<usize>,
    instances: usize,
    revision: u64,
    tick: EffectTick,
}

#[derive(Debug)]
pub(crate) struct EffectTick {
    effect: &'static str,
    expired: bool,
    changes: std::vec::IntoIter<super::MobEffectAction>,
    detached_expiry: Option<(usize, i32)>,
}

/// `LivingEntity.tickEffects`: each active effect's `MobEffectInstance.tickServer`.
/// `after_effect` runs after each effect's tick, before its countdown, so a
/// hurt the tick dealt finishes there: `Enderman.hurtServer` teleports inside
/// the hurt, before the next effect's hurt draws (#1608).
pub(crate) fn tick_effects_until_hurt(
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
