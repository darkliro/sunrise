use super::*;

/// LivingEntity.pushEntities: every pushable entity overlapping the box is
/// pushed apart from this one (`doPush(e)` = `e.push(this)`); pushes of other
/// mobs are `Push` events their tick picks up.
#[cfg(test)]
pub(crate) fn push_entities(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) {
    push_entities_until_hurt(m, w, level, events, false);
}

pub(crate) fn push_entities_until_hurt(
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

pub(crate) fn apply_entity_pushes(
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
pub(crate) fn burn_undead(m: &mut Mob, w: &MobWorld, events: &mut Vec<MobEvent>) {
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
