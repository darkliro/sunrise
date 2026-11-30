use super::*;

/// Hostless backing for [`mod_api::InsideEntityView`] used only in standalone
/// mob unit tests without a live `Game`. Game-owned mob ticks pause and flush
/// through `Game::flush_mob_inside_live` with a live level loan.
pub(crate) struct MobInsideAccess<'a, 'w, 'l> {
    pub(crate) m: &'a mut Mob,
    pub(crate) w: &'a MobWorld<'w>,
    pub(crate) level: &'a mut DamageLevel<'l>,
    pub(crate) events: &'a mut Vec<MobEvent>,
}

impl MobInsideAccess<'_, '_, '_> {
    pub(crate) fn in_loaded_world(&self, pos: [i32; 3]) -> bool {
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
pub(crate) struct MobInside<'a, 'w, 'l> {
    pub(crate) m: &'a mut Mob,
    pub(crate) w: &'a MobWorld<'w>,
    pub(crate) level: &'a mut DamageLevel<'l>,
    pub(crate) events: &'a mut Vec<MobEvent>,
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
