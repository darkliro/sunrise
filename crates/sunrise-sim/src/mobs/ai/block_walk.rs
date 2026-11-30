use super::*;

pub(crate) fn start_block_walk(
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
pub(crate) struct MobBlockWalk {
    pub(crate) movement: sunrise_world::entity_move::MovementRecord,
    pub(crate) stationary: Option<crate::block_contact::BoxCellSweep>,
    pub(crate) stationary_done: bool,
    pub(crate) travel: crate::block_contact::MovementSweep,
    pub(crate) visited: crate::fast_hash::FxHashSet<i64>,
    pub(crate) effects: mod_api::InsideEffects,
    pub(crate) temperature: InsideTemperature,
}

impl MobBlockWalk {
    pub(crate) fn run(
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
