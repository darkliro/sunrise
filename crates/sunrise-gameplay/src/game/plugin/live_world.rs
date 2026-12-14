//! Scoped live `World` view over the resident `ServerGame` level.
use std::collections::BTreeMap;
use std::sync::Arc;

use mod_api::EntityRef;
use sunrise_core::nbt::{Compound, JavaString, Tag};
use sunrise_game_data::gamerules::Value as RuleValue;
use sunrise_gameplay_common::game::clip_ray::ClipRayGameExt1 as _;
use sunrise_gameplay_common::game::commands_common::target_id;
use sunrise_gameplay_common::game::entity::{Entity as GameEntity, EntityHandle};
use sunrise_items::items::ItemStack as GameItemStack;
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::entity::{Entity, EntityId, EntityUuid, LivingEntity};
use sunrise_plugin_sdk::environment::{
    Difficulty, Environment, GameRuleValue, WeatherState, WorldBorder,
};
use sunrise_plugin_sdk::error::{SdkError, SdkResult};
use sunrise_plugin_sdk::identity::WorldId;
use sunrise_plugin_sdk::inventory::Inventory;
use sunrise_plugin_sdk::item::{ItemStack, MaterialId};
use sunrise_plugin_sdk::pdc::{NamespacedKey, PdcValue, PersistentDataContainer};
use sunrise_plugin_sdk::spatial::{BlockPos, ChunkPos, Location, Vec3};
use sunrise_plugin_sdk::world::{BlockState, ContainerWorld, EntitySnapshot, RayTraceHit, World};
use sunrise_plugin_sdk::world_services::BoundingBox;
use sunrise_world::chunk::BlockState as GameBlockState;
use sunrise_world::registry::BlockStateId;

use crate::game::ServerGame;
use crate::game::server_side::explosion::BlockInteraction;

const MAX_RAY_TRACE_DISTANCE: f64 = 512.0;
const DEFAULT_BIOME: NamespacedKey = NamespacedKey::minecraft_static("plains");
/// Reserved PDC key that `Entity::persistent_data` maps onto, so the bytes live in the entity's
/// saved `minecraft:custom_data` component and are visible through both read seams.
const PERSISTENT_DATA_KEY: NamespacedKey =
    NamespacedKey::from_static("sunrise_plugin_sdk", "persistent_data");

/// The level's `World` as plugins see it while a `with_world` call runs.
pub struct LiveWorld<'a, 'g> {
    game: &'a mut ServerGame<'g>,
    id: WorldId,
    border: WorldBorder,
}

impl<'a, 'g> LiveWorld<'a, 'g> {
    pub fn new(game: &'a mut ServerGame<'g>, id: WorldId) -> Self {
        let border = border_from_game(&game.common.border);
        Self { game, id, border }
    }

    fn block_state(&self, state: BlockStateId) -> BlockState {
        let Some(descriptor) = self.game.common.pack.assets.registry.state(state) else {
            return BlockState::air();
        };
        BlockState {
            material: MaterialId::parse(&descriptor.name).unwrap_or(MaterialId::AIR),
            properties: descriptor
                .properties
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<BTreeMap<_, _>>(),
        }
    }

    fn resolve_handle(&self, id: EntityId) -> Option<EntityHandle> {
        let raw = u32::try_from(id.as_u64()).ok()?;
        let handles: Vec<EntityHandle> = self.game.entity_handles().collect();
        handles.into_iter().find(|handle| {
            sunrise_gameplay_common::with_entity!(self.game, *handle, entity
                => entity.id() == raw && !entity.is_removed())
        })
    }

    fn entity_ref(&self, id: u32) -> Option<EntityRef> {
        self.game
            .common
            .native_lifecycle
            .epoch()
            .map(|epoch| EntityRef::new(epoch, id))
    }
}

impl World for LiveWorld<'_, '_> {
    fn id(&self) -> &WorldId {
        &self.id
    }

    fn get_block(&self, pos: BlockPos) -> BlockState {
        self.block_state(self.game.common.world.block(pos.x, pos.y, pos.z))
    }

    fn set_block(&mut self, pos: BlockPos, state: BlockState) -> SdkResult<()> {
        let mut properties = sunrise_world::block_state_properties::BlockProperties::new();
        for (key, value) in &state.properties {
            properties.insert(key.clone(), value.clone());
        }
        let descriptor = GameBlockState {
            name: state.material.key().to_string(),
            properties,
        };
        let id = self
            .game
            .common
            .pack
            .assets
            .registry
            .resolve(&descriptor)
            .map_err(|error| SdkError::InvalidArgument(error.to_string()))?;
        self.game
            .common
            .world
            .set(pos.x, pos.y, pos.z, id)
            .map_err(|error| SdkError::PluginError(error.to_string()))
    }

    fn highest_block_y(&self, x: i32, z: i32) -> i32 {
        let facts = self.game.common.res.facts();
        let surface = self
            .game
            .common
            .world
            .world_surface(x, z, |state| facts.is_air(state));
        if surface <= self.game.common.world.bottom_y() {
            0
        } else {
            surface - 1
        }
    }

    fn is_chunk_loaded(&self, chunk: ChunkPos) -> bool {
        self.game
            .common
            .world
            .chunks
            .contains_key(&(chunk.x, chunk.z))
    }

    fn entities_in_box(&self, bounds: &BoundingBox) -> Vec<EntitySnapshot> {
        let handles: Vec<EntityHandle> = self.game.entity_handles().collect();
        let mut found = Vec::new();
        for handle in handles {
            sunrise_gameplay_common::with_entity!(self.game, handle, entity => {
                if !entity.is_removed() {
                    let position = entity.position();
                    let [yaw, pitch] = entity.rotation();
                    let location = Location::new(
                        self.id.clone(),
                        position.x,
                        position.y,
                        position.z,
                        yaw,
                        pitch,
                    );
                    if bounds.contains(location.block_pos()) {
                        let native = entity.native_type();
                        if let Ok(kind) = NamespacedKey::parse(native.as_ref()) {
                            found.push(EntitySnapshot::new(
                                u64::from(entity.id()),
                                kind,
                                location,
                            ));
                        }
                    }
                }
            });
        }
        found
    }

    fn environment(&self) -> Environment {
        match self.id.as_str() {
            "minecraft:overworld" => Environment::Normal,
            "minecraft:the_nether" => Environment::Nether,
            "minecraft:the_end" => Environment::TheEnd,
            _ => Environment::Custom,
        }
    }

    fn difficulty(&self) -> Difficulty {
        match self.game.common.ui.difficulty {
            0 => Difficulty::Peaceful,
            1 => Difficulty::Easy,
            2 => Difficulty::Normal,
            _ => Difficulty::Hard,
        }
    }

    fn set_difficulty(&mut self, difficulty: Difficulty) {
        let index = match difficulty {
            Difficulty::Peaceful => 0,
            Difficulty::Easy => 1,
            Difficulty::Normal => 2,
            Difficulty::Hard => 3,
            // A difficulty this build predates: leave the world's own value alone rather than
            // silently forcing one of the four we know.
            _ => return,
        };
        self.game.set_difficulty_forced(index);
    }

    fn time(&self) -> i64 {
        self.game.common.world.day_time
    }

    fn set_time(&mut self, ticks: i64) {
        let clock = self.game.common.level_clock_name(self.game.common.dim);
        self.game.common.set_command_clock_time(&clock, ticks);
    }

    fn full_time(&self) -> i64 {
        self.game.common.world.game_time
    }

    fn weather(&self) -> WeatherState {
        let weather = &self.game.common.world.weather;
        if weather.thundering {
            WeatherState::Thunder {
                duration_ticks: weather.thunder_time.max(0) as u32,
            }
        } else if weather.raining {
            WeatherState::Rain {
                duration_ticks: weather.rain_time.max(0) as u32,
            }
        } else {
            WeatherState::Clear {
                duration_ticks: weather.clear_time.max(0) as u32,
            }
        }
    }

    fn set_weather(&mut self, weather: WeatherState) {
        let (clear, ticks, raining, thundering) = match weather {
            WeatherState::Clear { duration_ticks } => (duration_ticks as i32, 0, false, false),
            WeatherState::Rain { duration_ticks } => (0, duration_ticks as i32, true, false),
            WeatherState::Thunder { duration_ticks } => (0, duration_ticks as i32, true, true),
            // Same rule as `set_difficulty`: an unknown request is ignored, not coerced to clear.
            _ => return,
        };
        self.game
            .set_weather_parameters(self.id.as_str(), clear, ticks, raining, thundering);
    }

    fn game_rule(&self, name: &str) -> Option<GameRuleValue> {
        match self.game.common.ui.rules.get(name) {
            Some(RuleValue::Bool(value)) => Some(GameRuleValue::Bool(value)),
            Some(RuleValue::Int(value)) => Some(GameRuleValue::Int(value)),
            None => None,
        }
    }

    fn set_game_rule(&mut self, name: &str, value: GameRuleValue) -> SdkResult<()> {
        let Some(rule) = self.game.common.ui.rules.rule(name).cloned() else {
            return Err(SdkError::InvalidArgument(format!(
                "unknown game rule: {name}"
            )));
        };
        let value = match (value, rule.default) {
            (GameRuleValue::Bool(value), RuleValue::Bool(_)) => RuleValue::Bool(value),
            (GameRuleValue::Int(value), RuleValue::Int(_))
                if (rule.min..=rule.max).contains(&value) =>
            {
                RuleValue::Int(value)
            }
            (value, _) => {
                return Err(SdkError::InvalidArgument(format!(
                    "invalid value for game rule {name}: {value:?}"
                )));
            }
        };
        self.game.set_game_rule(&rule, value, None);
        Ok(())
    }

    fn world_border(&self) -> &WorldBorder {
        &self.border
    }

    fn set_world_border(&mut self, border: WorldBorder) {
        let live = &mut self.game.common.border;
        if live
            .set_center([border.center_x(), border.center_z()])
            .is_ok()
            && live.set_size(border.size()).is_ok()
        {
            live.damage_per_block = border.damage_amount();
            live.safe_zone = border.damage_buffer();
            live.warning_distance = border.warning_distance();
            live.warning_time = border.warning_time();
            self.border = border;
        }
    }

    fn spawn_entity(&mut self, kind: NamespacedKey, location: Location) -> SdkResult<EntityId> {
        let target = self
            .game
            .summon_from_compound(
                kind.to_string().as_str(),
                [location.x, location.y, location.z],
                Compound::new(),
            )
            .map_err(|error| SdkError::PluginError(format!("{error:?}")))?;
        let id = target
            .and_then(target_id)
            .ok_or_else(|| SdkError::PluginError(format!("the game did not spawn {kind}")))?;
        Ok(EntityId::new(u64::from(id)))
    }

    fn spawn_entity_with_data(
        &mut self,
        kind: &str,
        location: Location,
        data: Option<Vec<u8>>,
    ) -> SdkResult<EntityId> {
        let id = self.spawn_entity(NamespacedKey::parse(kind)?, location)?;
        let Some(data) = data else {
            return Ok(id);
        };
        let mut applied = false;
        self.with_entity(id, &mut |entity| {
            applied = entity.set_persistent_data(Some(data.clone()));
        });
        if applied {
            return Ok(id);
        }
        self.remove_entity(id);
        Err(SdkError::Unsupported(format!(
            "the host did not persist entity data for {kind}"
        )))
    }

    fn drop_item(&mut self, location: Location, item: ItemStack) -> SdkResult<EntityId> {
        let stack = GameItemStack {
            item: Arc::from(item.material.key().to_string().as_str()),
            count: u32::from(item.amount),
            damage: 0,
            extra: None,
        };
        self.game
            .add_item_entity(stack, [location.x, location.y, location.z], None, 10);
        Ok(EntityId::new(u64::from(self.game.server.next_entity)))
    }

    fn create_explosion(
        &mut self,
        location: Location,
        power: f32,
        set_fire: bool,
        break_blocks: bool,
    ) -> SdkResult<()> {
        if !power.is_finite() || power < 0.0 {
            return Err(SdkError::InvalidArgument(format!(
                "explosion power must be finite and non-negative, got {power}"
            )));
        }
        let interaction = if break_blocks {
            BlockInteraction::Destroy
        } else {
            BlockInteraction::Keep
        };
        self.game
            .server_explode(
                [location.x, location.y, location.z],
                power,
                interaction,
                set_fire,
            )
            .map_err(|error| SdkError::PluginError(error.to_string()))
    }

    fn strike_lightning(&mut self, location: Location, effect_only: bool) -> SdkResult<EntityId> {
        self.game
            .spawn_bolt([location.x, location.y, location.z], effect_only);
        let id = self
            .game
            .common
            .entities
            .bolts
            .last()
            .map(|bolt| bolt.id)
            .ok_or_else(|| {
                SdkError::PluginError("the game did not spawn a lightning bolt".to_owned())
            })?;
        Ok(EntityId::new(u64::from(id)))
    }

    fn biome(&self, pos: BlockPos) -> NamespacedKey {
        let zoom = self.game.server.streaming.biome_zoom;
        let biomes = sunrise_gameplay_common::world_biomes!(self.game);
        let name = self
            .game
            .common
            .world
            .biome_name_at_loaded_or(zoom, biomes, pos.x, pos.y, pos.z, false)
            .unwrap_or("minecraft:plains");
        NamespacedKey::parse(name).unwrap_or(DEFAULT_BIOME)
    }

    fn ray_trace_blocks(
        &self,
        start: Location,
        direction: Vec3,
        max_distance: f64,
    ) -> Option<RayTraceHit> {
        if !max_distance.is_finite() || max_distance < 0.0 {
            return None;
        }
        let length =
            (direction.x * direction.x + direction.y * direction.y + direction.z * direction.z)
                .sqrt();
        if !length.is_finite() || length == 0.0 {
            return None;
        }
        let reach = max_distance.min(MAX_RAY_TRACE_DISTANCE);
        let hit = self.game.clip_ray_fluids(
            [start.x, start.y, start.z],
            [
                direction.x / length,
                direction.y / length,
                direction.z / length,
            ],
            reach,
            false,
        )?;
        Some(RayTraceHit {
            block_pos: BlockPos::new(hit.pos[0], hit.pos[1], hit.pos[2]),
            hit_location: Location::at(self.id.clone(), hit.point[0], hit.point[1], hit.point[2]),
            block: self.block_state(
                self.game
                    .common
                    .world
                    .block(hit.pos[0], hit.pos[1], hit.pos[2]),
            ),
        })
    }

    fn with_block_entity(
        &mut self,
        pos: BlockPos,
        f: &mut dyn FnMut(&mut PersistentDataContainer),
    ) -> bool {
        let Some(data) = self.game.block_entity_nbt([pos.x, pos.y, pos.z]) else {
            return false;
        };
        let key = (pos.x, pos.y, pos.z);
        let mut pdc = pdc_from_tag(&data);
        let before = pdc.clone();
        f(&mut pdc);
        if pdc == before {
            return true;
        }
        // The save-source tag is where the engine keeps the fields its model has no slot for.
        let mut extras = self.game.common.world.block_entity_extras(key);
        let mut source = extras.source.clone().unwrap_or(data);
        write_pdc_into(&mut source, &pdc);
        extras.source = Some(source);
        self.game.common.world.set_block_entity_extras(key, extras);
        true
    }

    fn with_entity(&mut self, id: EntityId, f: &mut dyn FnMut(&mut dyn Entity)) -> bool {
        let Some(handle) = self.resolve_handle(id) else {
            return false;
        };
        let Ok(raw) = u32::try_from(id.as_u64()) else {
            return false;
        };
        let world = self.id.clone();
        let Some(mut entity) = LiveEntity::new(&mut *self.game, handle, raw, world) else {
            return false;
        };
        f(&mut entity);
        true
    }

    fn with_living_entity(
        &mut self,
        id: EntityId,
        f: &mut dyn FnMut(&mut dyn LivingEntity),
    ) -> bool {
        let Some(handle) = self.resolve_handle(id) else {
            return false;
        };
        if !matches!(handle, EntityHandle::Mob(_)) {
            return false;
        }
        let Ok(raw) = u32::try_from(id.as_u64()) else {
            return false;
        };
        let world = self.id.clone();
        let Some(mut entity) = LiveEntity::new(&mut *self.game, handle, raw, world) else {
            return false;
        };
        f(&mut entity);
        true
    }

    fn remove_entity(&mut self, id: EntityId) -> bool {
        if self.resolve_handle(id).is_none() {
            return false;
        }
        let Ok(raw) = u32::try_from(id.as_u64()) else {
            return false;
        };
        let Some(entity) = self.entity_ref(raw) else {
            return false;
        };
        self.game.entity_discard(entity)
    }
}

/// Scoped live `Entity` view over one entity of the level in place.
struct LiveEntity<'a, 'g> {
    game: &'a mut ServerGame<'g>,
    handle: EntityHandle,
    id: u32,
    uuid: EntityUuid,
    kind: NamespacedKey,
    world: WorldId,
    pdc: PersistentDataContainer,
    persistent_data: Option<Vec<u8>>,
}

impl<'a, 'g> LiveEntity<'a, 'g> {
    fn new(
        game: &'a mut ServerGame<'g>,
        handle: EntityHandle,
        id: u32,
        world: WorldId,
    ) -> Option<Self> {
        let native = sunrise_gameplay_common::with_entity!(game, handle, entity
            => entity.native_type().into_owned());
        let kind = NamespacedKey::parse(&native).ok()?;
        let uuid = game
            .common
            .persist
            .uuid_of(id)
            .map(uuid_from_ints)
            .unwrap_or_else(|| EntityUuid::new(u128::from(id)));
        let pdc = game
            .common
            .persist
            .raw
            .get(&id)
            .map(pdc_from_tag)
            .unwrap_or_default();
        let persistent_data = persistent_data_from(&pdc);
        Some(Self {
            game,
            handle,
            id,
            uuid,
            kind,
            world,
            pdc,
            persistent_data,
        })
    }
}

impl Entity for LiveEntity<'_, '_> {
    fn entity_id(&self) -> EntityId {
        EntityId::new(u64::from(self.id))
    }

    fn entity_uuid(&self) -> EntityUuid {
        self.uuid
    }

    fn kind(&self) -> &NamespacedKey {
        &self.kind
    }

    fn location(&self) -> Location {
        let world = self.world.clone();
        sunrise_gameplay_common::with_entity!(self.game, self.handle, entity => {
            let position = entity.position();
            let [yaw, pitch] = entity.rotation();
            Location::new(world, position.x, position.y, position.z, yaw, pitch)
        })
    }

    fn velocity(&self) -> Vec3 {
        sunrise_gameplay_common::with_entity!(self.game, self.handle, entity => {
            let velocity = entity.velocity();
            Vec3 {
                x: velocity.x,
                y: velocity.y,
                z: velocity.z,
            }
        })
    }

    fn set_velocity(&mut self, velocity: Vec3) -> SdkResult<()> {
        sunrise_gameplay_common::with_entity_mut!(self.game, self.handle, entity => {
            *entity.velocity_mut() =
                sunrise_core::geometry::Vec3::new(velocity.x, velocity.y, velocity.z);
        });
        Ok(())
    }

    fn teleport(&mut self, dest: Location) -> SdkResult<()> {
        let Some(entity) = self
            .game
            .common
            .native_lifecycle
            .epoch()
            .map(|epoch| EntityRef::new(epoch, self.id))
        else {
            return Err(SdkError::EntityNotFound(u64::from(self.id)));
        };
        if self.game.entity_teleport_to_level(
            entity,
            dest.world.as_str(),
            [dest.x, dest.y, dest.z],
            Some([dest.yaw, dest.pitch]),
        ) {
            Ok(())
        } else {
            Err(SdkError::PluginError(format!(
                "the game refused to teleport entity {}",
                self.id
            )))
        }
    }

    fn is_dead(&self) -> bool {
        sunrise_gameplay_common::with_entity!(self.game, self.handle, entity
            => entity.is_removed() || !entity.is_alive())
    }

    fn remove(&mut self) {
        if let Some(entity) = self
            .game
            .common
            .native_lifecycle
            .epoch()
            .map(|epoch| EntityRef::new(epoch, self.id))
        {
            self.game.entity_discard(entity);
        }
    }

    fn is_on_ground(&self) -> bool {
        sunrise_gameplay_common::with_entity!(self.game, self.handle, entity => entity.on_ground())
    }

    fn fire_ticks(&self) -> i32 {
        match self.handle {
            EntityHandle::Mob(index) => self
                .game
                .common
                .entities
                .mobs
                .get(index)
                .map_or(0, |mob| mob.fire_ticks),
            _ => 0,
        }
    }

    fn freeze_ticks(&self) -> i32 {
        0
    }

    fn custom_name(&self) -> Option<&Component> {
        None
    }

    fn pdc(&self) -> &PersistentDataContainer {
        &self.pdc
    }

    fn persistent_data(&self) -> Option<&[u8]> {
        self.persistent_data.as_deref()
    }

    fn set_persistent_data(&mut self, data: Option<Vec<u8>>) -> bool {
        let mut pdc = self.pdc.clone();
        match &data {
            Some(bytes) => {
                pdc.set(
                    PERSISTENT_DATA_KEY,
                    PdcValue::ByteArray(bytes.iter().map(|byte| *byte as i8).collect()),
                );
            }
            None => {
                pdc.remove(&PERSISTENT_DATA_KEY);
            }
        }

        let memory = &mut self.game.common.persist;
        let existed = memory.raw.contains_key(&self.id);
        let raw = memory
            .raw
            .entry(self.id)
            .or_insert_with(|| Tag::Compound(Compound::new()));
        write_pdc_into(raw, &pdc);
        if !existed && pdc.is_empty() {
            memory.raw.remove(&self.id);
        }

        // Provenance: only claim success when a fresh read of the saved compound returns `data`.
        let stored = memory
            .raw
            .get(&self.id)
            .map(pdc_from_tag)
            .and_then(|stored| persistent_data_from(&stored));
        if stored != data {
            return false;
        }
        self.pdc = pdc;
        self.persistent_data = stored;
        true
    }
}

impl LivingEntity for LiveEntity<'_, '_> {
    fn health(&self) -> f64 {
        self.living_mob().map_or(0.0, |mob| f64::from(mob.health))
    }

    fn max_health(&self) -> f64 {
        self.living_mob()
            .map_or(0.0, |mob| f64::from(mob.attrs.max_health))
    }

    fn damage(&mut self, amount: f64) -> SdkResult<()> {
        if !amount.is_finite() || amount < 0.0 {
            return Err(SdkError::InvalidArgument(format!(
                "invalid damage amount: {amount}"
            )));
        }
        let Some(entity) = self
            .game
            .common
            .native_lifecycle
            .epoch()
            .map(|epoch| EntityRef::new(epoch, self.id))
        else {
            return Err(SdkError::EntityNotFound(u64::from(self.id)));
        };
        match self
            .game
            .entity_hurt(entity, "minecraft:generic", amount as f32, None, None)
        {
            Some(_) => Ok(()),
            None => Err(SdkError::EntityNotFound(u64::from(self.id))),
        }
    }

    fn ai_enabled(&self) -> bool {
        self.living_mob().is_some_and(|mob| !mob.no_ai)
    }

    fn set_ai_enabled(&mut self, enabled: bool) {
        let _ = self.living_mob_mut().map(|mob| mob.no_ai = !enabled);
    }
}

impl LiveEntity<'_, '_> {
    fn living_mob(&self) -> Option<&sunrise_sim::mobs::Mob> {
        match self.handle {
            EntityHandle::Mob(index) => self.game.common.entities.mobs.get(index),
            _ => None,
        }
    }

    fn living_mob_mut(&mut self) -> Option<&mut sunrise_sim::mobs::Mob> {
        match self.handle {
            EntityHandle::Mob(index) => self.game.common.entities.mobs.get_mut(index),
            _ => None,
        }
    }
}

fn border_from_game(border: &sunrise_level::worldborder::WorldBorder) -> WorldBorder {
    let [center_x, center_z] = border.center();
    WorldBorder::new(
        center_x,
        center_z,
        border.size(),
        border.damage_per_block,
        border.safe_zone,
        border.warning_distance,
        border.warning_time,
    )
    .unwrap_or_default()
}

fn uuid_from_ints(uuid: [i32; 4]) -> EntityUuid {
    let parts = uuid.map(|part| u128::from(part as u32));
    EntityUuid::new((parts[0] << 96) | (parts[1] << 64) | (parts[2] << 32) | parts[3])
}

fn persistent_data_from(pdc: &PersistentDataContainer) -> Option<Vec<u8>> {
    match pdc.get(&PERSISTENT_DATA_KEY) {
        Some(PdcValue::ByteArray(bytes)) => Some(bytes.iter().map(|byte| *byte as u8).collect()),
        _ => None,
    }
}

fn pdc_from_tag(tag: &Tag) -> PersistentDataContainer {
    let Some(Tag::Compound(components)) = tag.get("components") else {
        return PersistentDataContainer::new();
    };
    let Some(Tag::Compound(data)) = components.get(&JavaString::from("minecraft:custom_data"))
    else {
        return PersistentDataContainer::new();
    };
    pdc_from_compound(data)
}

fn pdc_from_compound(compound: &Compound) -> PersistentDataContainer {
    let mut pdc = PersistentDataContainer::new();
    for (key, value) in compound {
        let Ok(key) = NamespacedKey::parse(&key.to_string_lossy()) else {
            continue;
        };
        if let Some(value) = pdc_value(value) {
            pdc.set(key, value);
        }
    }
    pdc
}

fn pdc_value(tag: &Tag) -> Option<PdcValue> {
    Some(match tag {
        Tag::Byte(value) => PdcValue::Byte(*value),
        Tag::Short(value) => PdcValue::Short(*value),
        Tag::Int(value) => PdcValue::Int(*value),
        Tag::Long(value) => PdcValue::Long(*value),
        Tag::Float(value) => PdcValue::Float(f32::from_bits(*value)),
        Tag::Double(value) => PdcValue::Double(f64::from_bits(*value)),
        Tag::String(value) => PdcValue::String(value.to_string_lossy()),
        Tag::ByteArray(value) => {
            PdcValue::ByteArray(value.iter().map(|byte| *byte as i8).collect())
        }
        Tag::IntArray(value) => PdcValue::IntArray(value.clone()),
        Tag::LongArray(value) => PdcValue::LongArray(value.clone()),
        Tag::Compound(value) => PdcValue::Container(pdc_from_compound(value)),
        _ => return None,
    })
}

fn tag_from_pdc(value: &PdcValue) -> Option<Tag> {
    Some(match value {
        PdcValue::Byte(value) => Tag::Byte(*value),
        PdcValue::Short(value) => Tag::Short(*value),
        PdcValue::Int(value) => Tag::Int(*value),
        PdcValue::Long(value) => Tag::Long(*value),
        PdcValue::Float(value) => Tag::Float(value.to_bits()),
        PdcValue::Double(value) => Tag::Double(value.to_bits()),
        PdcValue::String(value) => Tag::String(value.as_str().into()),
        PdcValue::ByteArray(value) => {
            Tag::ByteArray(value.iter().map(|byte| *byte as u8).collect())
        }
        PdcValue::IntArray(value) => Tag::IntArray(value.clone()),
        PdcValue::LongArray(value) => Tag::LongArray(value.clone()),
        PdcValue::Container(container) => {
            let mut compound = Compound::new();
            for key in container.keys() {
                let Some(value) = container.get(key) else {
                    continue;
                };
                let Some(tag) = tag_from_pdc(value) else {
                    continue;
                };
                compound.insert(JavaString::from(key.to_string().as_str()), tag);
            }
            Tag::Compound(compound)
        }
        // `PdcValue` is `#[non_exhaustive]`: a tag this build cannot represent is dropped rather
        // than written back as something else.
        _ => return None,
    })
}

fn write_pdc_into(tag: &mut Tag, pdc: &PersistentDataContainer) {
    let Tag::Compound(root) = tag else {
        return;
    };
    let mut components = match root.remove(&JavaString::from("components")) {
        Some(Tag::Compound(components)) => components,
        _ => Compound::new(),
    };
    if pdc.is_empty() {
        components.remove(&JavaString::from("minecraft:custom_data"));
    } else {
        let mut data = Compound::new();
        for key in pdc.keys() {
            let Some(value) = pdc.get(key) else {
                continue;
            };
            let Some(tag) = tag_from_pdc(value) else {
                continue;
            };
            data.insert(JavaString::from(key.to_string().as_str()), tag);
        }
        components.insert(
            JavaString::from("minecraft:custom_data"),
            Tag::Compound(data),
        );
    }
    if components.is_empty() {
        root.remove(&JavaString::from("components"));
    } else {
        root.insert(JavaString::from("components"), Tag::Compound(components));
    }
}

impl ContainerWorld for LiveWorld<'_, '_> {
    fn with_container(&mut self, pos: BlockPos, f: &mut dyn FnMut(&mut Inventory)) -> bool {
        let id = self.id.clone();
        super::live_container::with_container(&mut *self.game, &id, pos, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game::native_guest_turn_tests::with_resident_guests;
    use crate::game::plugin_host::SunrisePluginHost;
    use sunrise_plugin_sdk::server::ServerContext;

    fn overworld() -> WorldId {
        WorldId::new("minecraft:overworld").unwrap()
    }

    fn spawn_zombie(live: &mut crate::game::plugin_host::SunriseLiveServer<'_, '_>) -> EntityId {
        let world_id = overworld();
        let mut spawned = None;
        assert!(live.with_world(&world_id, &mut |world| {
            spawned = world
                .spawn_entity(
                    NamespacedKey::minecraft("zombie").unwrap(),
                    Location::at(world_id.clone(), 3.5, 64.0, 5.5),
                )
                .ok();
        }));
        spawned.expect("the fixture spawns a zombie")
    }

    #[test]
    fn persistent_data_round_trips_through_pdc_and_a_second_call() {
        with_resident_guests(|game| {
            let mut host = SunrisePluginHost::new();
            let world_id = overworld();
            host.with_live_server(game, |live| {
                let id = spawn_zombie(live);

                let mut replaced = false;
                assert!(live.with_world(&world_id, &mut |world| {
                    assert!(world.with_entity(id, &mut |entity| {
                        assert_eq!(entity.persistent_data(), None);
                        replaced = entity.set_persistent_data(Some(vec![1, 2, 3]));
                        assert!(replaced, "the live host must persist entity data");
                        assert_eq!(entity.persistent_data(), Some(&[1_u8, 2, 3][..]));
                    }));
                }));

                let mut reread = None;
                let mut pdc_value = None;
                assert!(live.with_world(&world_id, &mut |world| {
                    assert!(world.with_entity(id, &mut |entity| {
                        reread = entity.persistent_data().map(<[u8]>::to_vec);
                        pdc_value = entity.pdc().get(&PERSISTENT_DATA_KEY).cloned();
                    }));
                }));
                assert_eq!(reread, Some(vec![1, 2, 3]));
                assert_eq!(pdc_value, Some(PdcValue::ByteArray(vec![1, 2, 3])));

                let mut cleared = false;
                assert!(live.with_world(&world_id, &mut |world| {
                    assert!(world.with_entity(id, &mut |entity| {
                        cleared = entity.set_persistent_data(None);
                    }));
                }));
                let mut after_clear = Some(vec![9_u8]);
                assert!(live.with_world(&world_id, &mut |world| {
                    assert!(world.with_entity(id, &mut |entity| {
                        after_clear = entity.persistent_data().map(<[u8]>::to_vec);
                        assert!(entity.pdc().get(&PERSISTENT_DATA_KEY).is_none());
                    }));
                }));
                assert!(cleared);
                assert_eq!(after_clear, None);
            });
        });
    }

    #[test]
    fn spawn_entity_with_data_persists_or_fails() {
        with_resident_guests(|game| {
            let mut host = SunrisePluginHost::new();
            let world_id = overworld();
            host.with_live_server(game, |live| {
                let mut id = None;
                assert!(live.with_world(&world_id, &mut |world| {
                    id = world
                        .spawn_entity_with_data(
                            "minecraft:zombie",
                            Location::at(world_id.clone(), 3.5, 64.0, 5.5),
                            Some(vec![7, 8, 9]),
                        )
                        .ok();
                }));
                let id = id.expect("spawn_entity_with_data returns the spawn");
                let mut reread = None;
                assert!(live.with_world(&world_id, &mut |world| {
                    assert!(world.with_entity(id, &mut |entity| {
                        reread = entity.persistent_data().map(<[u8]>::to_vec);
                    }));
                }));
                assert_eq!(reread, Some(vec![7, 8, 9]));
            });
        });
    }
}
