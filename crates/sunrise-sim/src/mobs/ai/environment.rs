use super::*;

/// `HoneyBlock.entityInside` for a mob: a falling mob beside the honey block at
/// `p` slides down it (`isSlidingDown`, `doSlideMovement`, `maybeDoSlideEffects`).
pub(crate) fn honey_slide(
    m: &mut Mob,
    p: [i32; 3],
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) {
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
pub(crate) fn in_rain(m: &Mob, w: &MobWorld) -> bool {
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
pub(crate) fn axolotl_air_step(m: &Mob, w: &MobWorld) -> AirStep {
    let breathes = m.fluids.in_water || in_rain(m, w);
    AirStep::own(m.air, super::axolotl::MAX_AIR, breathes)
}

/// `Nautilus.baseTick`: `LivingEntity.baseTick` refills the air of this
/// water breather, then `Nautilus.handleAirSupply` (a mob with AI) takes it
/// back out of water, where the nautilus dries out.
pub(crate) fn nautilus_air_step(m: &mut Mob) -> Option<AirStep> {
    const MAX_AIR: i32 = 300;
    if !m.alive() {
        m.air = MAX_AIR;
        return None;
    }
    Some(AirStep::own(m.air, MAX_AIR, m.fluids.in_water))
}

/// Apply `breath` to the air `step` decided on, and what running out of air does.
pub(crate) fn finish_air(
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
pub(crate) fn eye_bounds(width: f32, eye: [f64; 3]) -> Aabb {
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
pub(crate) fn in_wall(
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
pub(crate) struct InsideTemperature {
    burning: bool,
    freezing: bool,
    fire_ticks: i32,
}

impl InsideTemperature {
    pub(crate) fn read(m: &Mob) -> Self {
        Self {
            burning: m.is_on_fire(),
            freezing: m.ticks_frozen > 0,
            fire_ticks: m.fire_ticks,
        }
    }

    pub(crate) fn finish(self, m: &mut Mob, w: &MobWorld, events: &mut Vec<MobEvent>) {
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
pub(crate) fn can_breathe_under_water(m: &Mob, w: &MobWorld<'_>) -> bool {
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
pub(crate) fn keeps_its_air(m: &Mob) -> bool {
    m.species() == Species::IronGolem
}

/// `LivingEntity.decreaseAirSupply` starts with `getAttribute(OXYGEN_BONUS)`, and
/// `AttributeMap.getInstance` makes the instance, which `AttributeMap.pack` saves from then on.
pub(crate) fn make_oxygen_bonus(m: &mut Mob, w: &MobWorld) {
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
pub(crate) enum BaseTick {
    Done,
    Air(AirPause),
    AfterDamage { next: BaseStage },
}

pub(crate) fn base_tick(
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

pub(crate) fn continue_base_tick(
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
pub(crate) fn freeze_tick(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) {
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

pub(crate) fn play_ambient(m: &mut Mob, w: &MobWorld, events: &mut Vec<MobEvent>) {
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
pub(crate) fn turtle_ambient_silent(m: &Mob) -> bool {
    m.fluids.in_water || !m.ground.on_ground || m.is_baby()
}
