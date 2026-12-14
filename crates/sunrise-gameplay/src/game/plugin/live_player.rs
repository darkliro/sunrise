//! Scoped live `Player` view over a resident `ServerGame` player.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use mod_api::{
    Compound, GameMode as GameModeId, JavaString, LivingRef, PlayerRef as GamePlayerRef, Tag,
};
use sunrise_core::geometry::Vec3 as GameVec3;
use sunrise_gameplay_common::game::native_server::PlayerRead;
use sunrise_items::items::ItemStack as GameStack;
use sunrise_plugin_sdk::admin::ResourcePackRequest;
use sunrise_plugin_sdk::attribute::{Attribute, AttributeInstance};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::data_components::DataComponentMap;
use sunrise_plugin_sdk::error::{SdkError, SdkResult};
use sunrise_plugin_sdk::feedback::Title;
use sunrise_plugin_sdk::identity::{InventoryId, PlayerId, PlayerRef};
use sunrise_plugin_sdk::inventory::{Inventory, InventoryKind, InventoryView};
use sunrise_plugin_sdk::item::{ItemStack, MaterialId};
use sunrise_plugin_sdk::pdc::{NamespacedKey, PdcValue, PersistentDataContainer};
use sunrise_plugin_sdk::player::Player;
use sunrise_plugin_sdk::potion::{PotionEffect, PotionEffectType};
use sunrise_plugin_sdk::spatial::{Location, Vec3};
use sunrise_plugin_sdk::world_services::GameMode;
use sunrise_protocol::packets::play::{self, Clientbound as C};
use sunrise_sim::entities::Experience;
use sunrise_sim::lan::abilities::PlayerAbilities;
use sunrise_sim::lan::data::component_nbt;

use crate::game::ServerGame;

const MAIN_SLOTS: usize = 36;

pub struct LivePlayer<'a, 'g> {
    game: &'a mut ServerGame<'g>,
    id: PlayerId,
    handle: GamePlayerRef,
    conn: u32,
    name: String,
    online: bool,
    kicked: bool,
    location: Location,
    eye_height: f32,
    game_mode: GameMode,
    health: f32,
    food_level: u8,
    exp_level: u32,
    exp_progress: f32,
    total_experience: u32,
    inventory: Inventory,
    ender_chest: Inventory,
    /// Original game stacks by SDK slot, for the main inventory and ender chest.
    inventory_original: Vec<Option<GameStack>>,
    ender_original: Vec<Option<GameStack>>,
    /// SDK mirrors as built at construction, to detect slots the plugin never touched.
    inventory_initial: Vec<Option<ItemStack>>,
    ender_initial: Vec<Option<ItemStack>>,
    open_view: Option<InventoryView>,
    pdc: PersistentDataContainer,
    pdc_original: BTreeMap<NamespacedKey, PdcValue>,
    allow_flight: bool,
    flying: bool,
    fly_speed: f32,
    walk_speed: f32,
    sneaking: bool,
    velocity: Vec3,
    permission: u8,
    locale: String,
    ping_ms: u32,
    ip_address: Option<String>,
}

impl<'a, 'g> LivePlayer<'a, 'g> {
    /// Build owned mirrors for an online player, dead or alive.
    pub fn enter(game: &'a mut ServerGame<'g>, id: PlayerId) -> Option<Self> {
        if !game.common.is_logical_server() {
            return None;
        }
        let host = game.server.lan.as_ref()?;
        let guest = host.hub.online_players().find(|g| g.uuid == id.as_u128())?;
        let conn = guest.conn;
        let epoch = game.common.native_lifecycle.epoch()?;
        let handle = mod_api::__private::game::player_ref(
            mod_api::EntityRef::new(epoch, guest.entity_id as u32),
            guest.uuid,
        );
        let name = guest.name.clone();
        let dimension = guest.dimension.clone();
        let ping_ms = guest.latency.load(Ordering::Relaxed).max(0) as u32;
        let locale = guest.info.language.clone();
        let ip_address = Some(guest.ip_address().to_owned());
        let eye_height = guest.eye_height() as f32;
        let permission = guest.permission;
        let fallback_health = guest.health;
        let fallback_food = guest.food;
        let (x, y, z, yaw, pitch) = (
            guest.position[0],
            guest.position[1],
            guest.position[2],
            guest.yaw,
            guest.pitch,
        );

        let (game_mode, health, food_level, exp_level, exp_progress, total_experience) =
            match game.player_handle_read(handle)? {
                PlayerRead::Acting { mode, body, .. } => (
                    mode.and_then(sdk_game_mode).unwrap_or(GameMode::Survival),
                    body.map_or(fallback_health, |p| p.health.health()),
                    body.map_or(fallback_food, |p| p.health.food.food) as u8,
                    game.common.experience.level.max(0) as u32,
                    game.common.experience.progress,
                    game.common.experience.total.max(0) as u32,
                ),
                PlayerRead::Guest(g) => (
                    sdk_game_mode(g.game_mode).unwrap_or(GameMode::Survival),
                    g.health,
                    g.food as u8,
                    g.xp_level.max(0) as u32,
                    g.xp_progress,
                    g.xp_total.max(0) as u32,
                ),
            };

        let (inventory, ender_chest, inventory_original, ender_original) =
            match game.player_handle_read(handle)? {
                PlayerRead::Acting { .. } => (
                    inventory_from_game(
                        &game.common.inventory,
                        &game.common.armor,
                        &game.common.offhand,
                    ),
                    inventory_from_list(InventoryKind::EnderChest, &game.server.ender_items),
                    player_original_slots(
                        &game.common.inventory,
                        &game.common.armor,
                        &game.common.offhand,
                    ),
                    list_original_slots(InventoryKind::EnderChest, &game.server.ender_items),
                ),
                PlayerRead::Guest(g) => (
                    inventory_from_game(&g.inventory, &g.armor, &g.offhand),
                    inventory_from_list(InventoryKind::EnderChest, &g.ender_items),
                    player_original_slots(&g.inventory, &g.armor, &g.offhand),
                    list_original_slots(InventoryKind::EnderChest, &g.ender_items),
                ),
            };
        let inventory_initial = inventory_snapshot(&inventory);
        let ender_initial = inventory_snapshot(&ender_chest);

        let (allow_flight, flying, fly_speed, walk_speed) = match game.player_handle_read(handle)? {
            PlayerRead::Acting {
                abilities, body, ..
            } => {
                let abilities = abilities.unwrap_or_default();
                (
                    abilities.may_fly,
                    body.map_or(abilities.flying, |p| p.flying),
                    body.map_or(abilities.flying_speed, |p| p.flying_speed),
                    abilities.walking_speed,
                )
            }
            PlayerRead::Guest(g) => (
                g.abilities.may_fly,
                g.abilities.flying,
                g.abilities.flying_speed,
                g.abilities.walking_speed,
            ),
        };

        let (sneaking, velocity) = match game.player_handle_read(handle)? {
            PlayerRead::Acting { body, .. } => (
                body.is_some_and(|p| p.shift_key_down),
                body.map_or(Vec3::default(), |p| vec3_from_game(p.velocity)),
            ),
            PlayerRead::Guest(g) => (
                g.sneaking,
                g.motion
                    .as_deref()
                    .map_or(Vec3::default(), |m| vec3_from_game(m.velocity)),
            ),
        };

        let pdc = game
            .player_persistent_data(handle)
            .map(pdc_from_compound)
            .unwrap_or_default();
        let pdc_original = pdc_snapshot(&pdc);
        let location = Location::new(
            sunrise_plugin_sdk::identity::WorldId::new(dimension).ok()?,
            x,
            y,
            z,
            yaw,
            pitch,
        );

        Some(Self {
            game,
            id,
            handle,
            conn,
            name,
            online: true,
            kicked: false,
            location,
            eye_height,
            game_mode,
            health,
            food_level,
            exp_level,
            exp_progress,
            total_experience,
            inventory,
            ender_chest,
            inventory_original,
            ender_original,
            inventory_initial,
            ender_initial,
            open_view: None,
            pdc,
            pdc_original,
            allow_flight,
            flying,
            fly_speed,
            walk_speed,
            sneaking,
            velocity,
            permission,
            locale,
            ping_ms,
            ip_address,
        })
    }

    fn send_packet(&self, packet: &C) {
        if self.online
            && !self.kicked
            && let Some(host) = self.game.server.lan.as_ref()
            && let Some(guest) = host.hub.guest(self.conn)
        {
            guest.send(packet);
        }
    }

    fn message_packet(&self, msg: &Component, overlay: bool) -> C {
        C::SystemChat(play::SystemChat {
            content: component_nbt(&component_value(msg)),
            overlay,
        })
    }

    fn set_guest_ability(&mut self, apply: impl FnOnce(&mut PlayerAbilities)) {
        let Some(host) = self.game.server.lan.as_mut() else {
            return;
        };
        let Some(index) = host.hub.guests.connection_index(self.conn) else {
            return;
        };
        let packet = host.hub.guests.update(index, |guest| {
            apply(&mut guest.abilities);
            guest.abilities_packet()
        });
        if let Some(guest) = host.hub.guest(self.conn) {
            guest.send(&packet);
        }
    }

    fn flush_inventory_and_velocity(&mut self) {
        let player_slots = merged_game_slots(
            &self.inventory,
            &self.inventory_original,
            &self.inventory_initial,
        );
        let (main, armor, offhand) = player_slots_to_game(&player_slots);
        let ender = merged_game_slots(&self.ender_chest, &self.ender_original, &self.ender_initial);
        let velocity = GameVec3::new(self.velocity.x, self.velocity.y, self.velocity.z);
        self.game.native_as_resident_player(self.handle, |g| {
            g.common.inventory = main;
            g.common.armor = armor;
            g.common.offhand = offhand;
            g.server.ender_items = ender;
            if let Some(body) = g.common.player.as_mut() {
                body.velocity = velocity;
            }
        });
    }

    fn flush_pdc(&mut self) {
        let original = std::mem::take(&mut self.pdc_original);
        let mut current = BTreeSet::new();
        for key in self.pdc.keys() {
            current.insert(key.clone());
            if original.get(key) == self.pdc.get(key) {
                continue;
            }
            let Some(value) = self.pdc.get(key) else {
                continue;
            };
            let Some(tag) = tag_from_pdc(value) else {
                continue;
            };
            let raw = key.to_string();
            let java_key: JavaString = raw.as_str().into();
            let _ = self
                .game
                .player_set_persistent_data_key(self.handle, &java_key, Some(&tag));
        }
        for key in original.keys() {
            if current.contains(key) {
                continue;
            }
            let raw = key.to_string();
            let java_key: JavaString = raw.as_str().into();
            let _ = self
                .game
                .player_set_persistent_data_key(self.handle, &java_key, None);
        }
    }

    fn flush(&mut self) {
        if !self.online || self.kicked {
            return;
        }
        if self.health.is_finite() {
            let _ = self
                .game
                .living_set_health(LivingRef::new(self.handle.entity()), self.health);
        }
        let _ = self
            .game
            .player_set_food_level(self.handle, i32::from(self.food_level.min(20)));
        if let Some(api_mode) = GameModeId::from_id(self.game_mode_id()) {
            let _ = self.game.player_set_game_mode(self.handle, api_mode);
        }
        let level = self.exp_level.min(i32::MAX as u32) as i32;
        let _ = self.game.player_set_experience_levels(self.handle, level);
        let total = self.total_experience.min(i32::MAX as u32) as i32;
        let _ = self.game.player_set_total_experience(self.handle, total);
        let limit = Experience::needed(level).max(1) as f32;
        let points = (self.exp_progress.clamp(0.0, 1.0) * limit) as i32;
        let _ = self.game.player_set_experience_points(self.handle, points);
        self.flush_inventory_and_velocity();
        self.flush_pdc();
        if self.sneaking != self.guest_sneaking()
            && let Some(host) = self.game.server.lan.as_mut()
            && let Some(index) = host.hub.guests.connection_index(self.conn)
        {
            host.hub
                .guests
                .update(index, |g| g.sneaking = self.sneaking);
        }
        if self.permission != self.guest_permission()
            && let Some(host) = self.game.server.lan.as_mut()
            && let Some(index) = host.hub.guests.connection_index(self.conn)
        {
            host.hub
                .guests
                .update(index, |g| g.permission = self.permission);
        }
        let (allow_flight, flying, fly_speed, walk_speed) = (
            self.allow_flight,
            self.flying,
            self.fly_speed,
            self.walk_speed,
        );
        self.set_guest_ability(move |abilities| {
            abilities.may_fly = allow_flight;
            abilities.flying = flying;
            abilities.flying_speed = fly_speed;
            abilities.walking_speed = walk_speed;
        });
    }

    fn guest_sneaking(&self) -> bool {
        self.game
            .server
            .lan
            .as_ref()
            .and_then(|host| host.hub.guest(self.conn))
            .is_some_and(|g| g.sneaking)
    }

    fn guest_permission(&self) -> u8 {
        self.game
            .server
            .lan
            .as_ref()
            .and_then(|host| host.hub.guest(self.conn))
            .map_or(self.permission, |g| g.permission)
    }

    fn game_mode_id(&self) -> i32 {
        match self.game_mode {
            GameMode::Survival => 0,
            GameMode::Creative => 1,
            GameMode::Adventure => 2,
            GameMode::Spectator => 3,
            // Only reachable if the SDK adds a mode this build predates; the wire protocol has no
            // id for it, and the join path must still send one, so survival is the safe default.
            _ => 0,
        }
    }

    fn current_online(&self) -> bool {
        self.game
            .server
            .lan
            .as_ref()
            .and_then(|host| host.hub.guest(self.conn))
            .is_some_and(|g| g.participates_online() && !g.disconnect_pending)
    }
}

impl Drop for LivePlayer<'_, '_> {
    fn drop(&mut self) {
        self.flush();
    }
}

impl Player for LivePlayer<'_, '_> {
    fn id(&self) -> PlayerId {
        self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn player_ref(&self) -> PlayerRef {
        PlayerRef::new(self.id, self.name.clone())
    }

    fn location(&self) -> Location {
        self.location.clone()
    }

    fn teleport(&mut self, dest: Location) -> SdkResult<()> {
        let pos = [dest.x, dest.y, dest.z];
        let rotation = Some([dest.yaw, dest.pitch]);
        let moved = if dest.world == self.location.world {
            self.game
                .entity_teleport_to(self.handle.entity(), pos, rotation)
        } else {
            self.game.entity_teleport_to_level(
                self.handle.entity(),
                dest.world.as_str(),
                pos,
                rotation,
            )
        };
        if moved {
            self.location = dest;
            Ok(())
        } else {
            Err(SdkError::PluginError(
                "teleport refused by the game".to_owned(),
            ))
        }
    }

    fn game_mode(&self) -> GameMode {
        self.game_mode
    }

    fn set_game_mode(&mut self, mode: GameMode) {
        self.game_mode = mode;
    }

    fn health(&self) -> f32 {
        self.health
    }

    fn set_health(&mut self, health: f32) -> SdkResult<()> {
        if !health.is_finite() {
            return Err(SdkError::InvalidArgument(format!(
                "health must be finite, got {health}"
            )));
        }
        self.health = health;
        if self
            .game
            .living_set_health(LivingRef::new(self.handle.entity()), health)
        {
            Ok(())
        } else {
            Err(SdkError::PluginError(
                "player health could not be written".to_owned(),
            ))
        }
    }

    fn food_level(&self) -> u8 {
        self.food_level
    }

    fn set_food_level(&mut self, level: u8) {
        self.food_level = level.min(20);
    }

    fn inventory(&self) -> &Inventory {
        &self.inventory
    }

    fn inventory_mut(&mut self) -> &mut Inventory {
        &mut self.inventory
    }

    fn send_component(&mut self, msg: &Component) {
        let packet = self.message_packet(msg, false);
        self.send_packet(&packet);
    }

    fn kick(&mut self, reason: &Component) {
        let plain = reason.to_plain_text();
        let tag = Tag::compound([("text", Tag::String(plain.as_str().into()))]);
        if let Some(host) = self.game.server.lan.as_mut() {
            host.hub.kick(self.conn, tag);
        }
        self.online = false;
        self.kicked = true;
    }

    fn is_online(&self) -> bool {
        self.online && self.current_online()
    }

    fn exp_level(&self) -> u32 {
        self.exp_level
    }

    fn set_exp_level(&mut self, level: u32) {
        self.exp_level = level;
    }

    fn exp_progress(&self) -> f32 {
        self.exp_progress
    }

    fn set_exp_progress(&mut self, progress: f32) -> SdkResult<()> {
        if !progress.is_finite() || !(0.0..=1.0).contains(&progress) {
            return Err(SdkError::InvalidProgress(progress.to_string()));
        }
        self.exp_progress = progress;
        let limit = Experience::needed(self.exp_level.min(i32::MAX as u32) as i32).max(1) as f32;
        let points = (progress * limit) as i32;
        if self.game.player_set_experience_points(self.handle, points) {
            Ok(())
        } else {
            Err(SdkError::PluginError(
                "experience progress could not be written".to_owned(),
            ))
        }
    }

    fn total_experience(&self) -> u32 {
        self.total_experience
    }

    fn set_total_experience(&mut self, total: u32) {
        self.total_experience = total;
    }

    fn get_cooldown(&self, _material: &MaterialId) -> u32 {
        0
    }

    fn set_cooldown(&mut self, _material: MaterialId, _ticks: u32) {}

    fn has_cooldown(&self, _material: &MaterialId) -> bool {
        false
    }

    fn allow_flight(&self) -> bool {
        self.allow_flight
    }

    fn set_allow_flight(&mut self, allow: bool) {
        self.allow_flight = allow;
    }

    fn is_flying(&self) -> bool {
        self.flying
    }

    fn set_flying(&mut self, flying: bool) {
        self.flying = flying;
    }

    fn fly_speed(&self) -> f32 {
        self.fly_speed
    }

    fn set_fly_speed(&mut self, speed: f32) -> SdkResult<()> {
        if !speed.is_finite() {
            return Err(SdkError::InvalidArgument(format!(
                "fly speed must be finite, got {speed}"
            )));
        }
        self.fly_speed = speed;
        Ok(())
    }

    fn walk_speed(&self) -> f32 {
        self.walk_speed
    }

    fn set_walk_speed(&mut self, speed: f32) -> SdkResult<()> {
        if !speed.is_finite() {
            return Err(SdkError::InvalidArgument(format!(
                "walk speed must be finite, got {speed}"
            )));
        }
        self.walk_speed = speed;
        Ok(())
    }

    fn tab_list_header(&self) -> Option<&Component> {
        None
    }

    fn tab_list_footer(&self) -> Option<&Component> {
        None
    }

    fn set_tab_list_header_footer(
        &mut self,
        _header: Option<Component>,
        _footer: Option<Component>,
    ) {
    }

    fn player_list_name(&self) -> Option<&Component> {
        None
    }

    fn set_player_list_name(&mut self, _name: Option<Component>) {}

    fn ping_ms(&self) -> u32 {
        self.ping_ms
    }

    fn locale(&self) -> &str {
        &self.locale
    }

    fn send_resource_pack(&mut self, _req: ResourcePackRequest) {}

    fn open_inventory(
        &mut self,
        _inventory: Inventory,
        _title: Component,
    ) -> SdkResult<InventoryId> {
        Err(SdkError::PluginError(
            "inventory screens are not bridged to the game yet".to_owned(),
        ))
    }

    fn close_inventory(&mut self) {
        self.open_view = None;
    }

    fn open_view(&self) -> Option<&InventoryView> {
        self.open_view.as_ref()
    }

    fn open_view_mut(&mut self) -> Option<&mut InventoryView> {
        self.open_view.as_mut()
    }

    fn ender_chest(&self) -> &Inventory {
        &self.ender_chest
    }

    fn ender_chest_mut(&mut self) -> &mut Inventory {
        &mut self.ender_chest
    }

    fn has_permission(&self, _node: &str) -> bool {
        self.permission >= 1
    }

    fn is_op(&self) -> bool {
        self.permission >= 1
    }

    fn set_op(&mut self, op: bool) {
        self.permission = if op { 4 } else { 0 };
    }

    fn pdc(&self) -> &PersistentDataContainer {
        &self.pdc
    }

    fn pdc_mut(&mut self) -> &mut PersistentDataContainer {
        &mut self.pdc
    }

    fn potion_effects(&self) -> &[PotionEffect] {
        &[]
    }

    fn add_potion_effect(&mut self, _effect: PotionEffect) {}

    fn remove_potion_effect(&mut self, _kind: &PotionEffectType) {}

    fn attribute(&self, _attr: Attribute) -> Option<&AttributeInstance> {
        None
    }

    fn attribute_mut(&mut self, _attr: Attribute) -> Option<&mut AttributeInstance> {
        None
    }

    fn velocity(&self) -> Vec3 {
        self.velocity
    }

    fn set_velocity(&mut self, v: Vec3) {
        self.velocity = v;
    }

    fn is_sneaking(&self) -> bool {
        self.sneaking
    }

    fn set_sneaking(&mut self, sneaking: bool) {
        self.sneaking = sneaking;
    }

    fn eye_location(&self) -> Location {
        let mut location = self.location.clone();
        location.y += f64::from(self.eye_height);
        location
    }

    fn is_vanished(&self) -> bool {
        self.game
            .server
            .lan
            .as_ref()
            .is_some_and(|host| host.hub.hidden.contains_key(&self.handle.uuid()))
    }

    fn set_vanished(&mut self, vanished: bool) {
        let _ = self.game.player_hide(self.handle, vanished.then_some(1));
    }

    fn ip_address(&self) -> Option<&str> {
        self.ip_address.as_deref()
    }

    fn perform_command(&mut self, cmd: &str) -> SdkResult<bool> {
        Ok(self
            .game
            .perform_native_command(self.conn, self.permission, cmd, false)
            .unwrap_or(false))
    }

    fn send_action_bar(&mut self, msg: &Component) {
        let packet = self.message_packet(msg, true);
        self.send_packet(&packet);
    }

    fn send_title(&mut self, title: &Title) {
        let animation = C::SetTitlesAnimation(play::TitlesAnimation {
            fade_in: title.fade_in_ticks.min(i32::MAX as u32) as i32,
            stay: title.stay_ticks.min(i32::MAX as u32) as i32,
            fade_out: title.fade_out_ticks.min(i32::MAX as u32) as i32,
        });
        let subtitle = C::SetSubtitleText(play::Text {
            text: component_nbt(&component_value(&title.subtitle)),
        });
        let main = C::SetTitleText(play::Text {
            text: component_nbt(&component_value(&title.title)),
        });
        self.send_packet(&animation);
        self.send_packet(&subtitle);
        self.send_packet(&main);
    }
}

fn sdk_game_mode(id: i32) -> Option<GameMode> {
    match id {
        0 => Some(GameMode::Survival),
        1 => Some(GameMode::Creative),
        2 => Some(GameMode::Adventure),
        3 => Some(GameMode::Spectator),
        _ => None,
    }
}

fn component_value(component: &Component) -> serde_json::Value {
    let json = sunrise_plugin_sdk::component_json::to_mc_json(component);
    serde_json::from_str(&json)
        .unwrap_or_else(|_| serde_json::Value::String(component.to_plain_text()))
}

fn vec3_from_game(v: GameVec3) -> Vec3 {
    Vec3 {
        x: v.x,
        y: v.y,
        z: v.z,
    }
}

fn sdk_stack(stack: &GameStack) -> Option<ItemStack> {
    if stack.count == 0 || &*stack.item == "minecraft:air" {
        return None;
    }
    let material = MaterialId::parse(&stack.item).ok()?;
    let amount = u8::try_from(stack.count.min(99)).ok().filter(|a| *a > 0)?;
    ItemStack::new(material, amount).ok()
}

fn inventory_from_list(kind: InventoryKind, slots: &[Option<GameStack>]) -> Inventory {
    let mut inventory = Inventory::new(kind);
    for (index, slot) in slots.iter().enumerate() {
        if index >= inventory.size() {
            break;
        }
        if let Some(stack) = slot.as_ref().and_then(sdk_stack) {
            let _ = inventory.set(index, Some(stack));
        }
    }
    inventory
}

fn inventory_from_game(
    main: &[Option<GameStack>],
    armor: &[Option<GameStack>; 4],
    offhand: &Option<GameStack>,
) -> Inventory {
    let mut inventory = Inventory::new(InventoryKind::Player);
    for index in 0..MAIN_SLOTS {
        if let Some(stack) = main.get(index).and_then(|s| s.as_ref()).and_then(sdk_stack) {
            let _ = inventory.set(index, Some(stack));
        }
    }
    // SDK slot order is vanilla: feet, legs, chest, head; the game keeps head..feet.
    for (sdk_slot, game_index) in [(36, 3), (37, 2), (38, 1), (39, 0)] {
        if let Some(stack) = armor
            .get(game_index)
            .and_then(|s| s.as_ref())
            .and_then(sdk_stack)
        {
            let _ = inventory.set(sdk_slot, Some(stack));
        }
    }
    if let Some(stack) = offhand.as_ref().and_then(sdk_stack) {
        let _ = inventory.set(40, Some(stack));
    }
    inventory
}

fn inventory_snapshot(inventory: &Inventory) -> Vec<Option<ItemStack>> {
    (0..inventory.size())
        .map(|index| inventory.get(index).ok().flatten().cloned())
        .collect()
}

fn player_original_slots(
    main: &[Option<GameStack>],
    armor: &[Option<GameStack>; 4],
    offhand: &Option<GameStack>,
) -> Vec<Option<GameStack>> {
    let mut slots = vec![None; MAIN_SLOTS + 5];
    for index in 0..MAIN_SLOTS {
        slots[index] = main.get(index).and_then(|slot| slot.as_ref()).cloned();
    }
    // Same SDK slot order as `inventory_from_game`: feet, legs, chest, head.
    for (sdk_slot, game_index) in [(36, 3), (37, 2), (38, 1), (39, 0)] {
        slots[sdk_slot] = armor
            .get(game_index)
            .and_then(|slot| slot.as_ref())
            .cloned();
    }
    slots[40] = offhand.clone();
    slots
}

fn list_original_slots(kind: InventoryKind, slots: &[Option<GameStack>]) -> Vec<Option<GameStack>> {
    (0..kind.size())
        .map(|index| slots.get(index).and_then(|slot| slot.as_ref()).cloned())
        .collect()
}

static UNSUPPORTED_COMPONENT_WRITES: AtomicU64 = AtomicU64::new(0);

fn warn_unsupported_component_change(slot: usize, material: &MaterialId) {
    UNSUPPORTED_COMPONENT_WRITES.fetch_add(1, Ordering::Relaxed);
    // Full `DataComponentMap` <-> `StackData` serialization is deferred to Wave 7.
    log::warn!(
        "live_player: slot {slot} ({material}) changed item components that are not bridged yet; \
         these changes are dropped"
    );
}

#[cfg(test)]
fn unsupported_component_write_count() -> u64 {
    UNSUPPORTED_COMPONENT_WRITES.load(Ordering::Relaxed)
}

#[cfg(test)]
fn reset_unsupported_component_write_count() {
    UNSUPPORTED_COMPONENT_WRITES.store(0, Ordering::Relaxed);
}

fn unsupported_components_changed(
    current: &DataComponentMap,
    initial: Option<&DataComponentMap>,
) -> bool {
    let mut current = current.clone();
    current.damage = None;
    let mut initial = initial.cloned().unwrap_or_default();
    initial.damage = None;
    current != initial
}

fn merged_game_slots(
    current: &Inventory,
    original: &[Option<GameStack>],
    initial: &[Option<ItemStack>],
) -> Vec<Option<GameStack>> {
    let mut slots = original.to_vec();
    for (index, slot) in slots.iter_mut().enumerate() {
        let open = current
            .get(index)
            .ok()
            .flatten()
            .filter(|stack| !stack.is_empty());
        let was = initial.get(index).and_then(|slot| slot.as_ref());
        if open == was {
            // Untouched: keep the original stack whole (`damage` and `extra` included).
            continue;
        }
        *slot = merged_game_slot(index, open, slot.as_ref(), was);
    }
    slots
}

fn merged_game_slot(
    slot: usize,
    open: Option<&ItemStack>,
    original: Option<&GameStack>,
    initial: Option<&ItemStack>,
) -> Option<GameStack> {
    let stack = open?;
    let same_material = original
        .and_then(|base| MaterialId::parse(&base.item).ok())
        .is_some_and(|material| material == stack.material);
    if unsupported_components_changed(&stack.components, initial.map(|s| &s.components)) {
        warn_unsupported_component_change(slot, &stack.material);
    }
    if same_material && let Some(base) = original {
        let mut merged = base.clone();
        merged.count = u32::from(stack.amount);
        // Damage lives outside `extra`; keep the original when the SDK never saw one.
        merged.damage = stack.components.damage.unwrap_or(base.damage);
        return Some(merged);
    }
    Some(GameStack::new(
        &stack.material.to_string(),
        u32::from(stack.amount),
    ))
}

fn player_slots_to_game(
    slots: &[Option<GameStack>],
) -> (
    Vec<Option<GameStack>>,
    [Option<GameStack>; 4],
    Option<GameStack>,
) {
    let slot = |index: usize| slots.get(index).cloned().flatten();
    let main = (0..MAIN_SLOTS).map(slot).collect();
    let armor = [slot(39), slot(38), slot(37), slot(36)];
    (main, armor, slot(40))
}

fn pdc_from_compound(compound: &Compound) -> PersistentDataContainer {
    let mut pdc = PersistentDataContainer::new();
    for (key, tag) in compound {
        let Ok(key) = NamespacedKey::parse(&key.to_string_lossy()) else {
            continue;
        };
        if let Some(value) = pdc_value(tag) {
            pdc.set(key, value);
        }
    }
    pdc
}

fn pdc_snapshot(pdc: &PersistentDataContainer) -> BTreeMap<NamespacedKey, PdcValue> {
    pdc.keys()
        .filter_map(|key| pdc.get(key).map(|value| (key.clone(), value.clone())))
        .collect()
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
        PdcValue::Container(_) => return None,
        // `PdcValue` is `#[non_exhaustive]`: a tag this build cannot represent is dropped rather
        // than written back as something else.
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use sunrise_items::item_data::StackData;

    use super::*;
    use crate::game::native_guest_turn_tests::with_guests;
    use crate::game::plugin_host::SunrisePluginHost;
    use sunrise_plugin_sdk::server::ServerContext;

    fn enchanted_named_damaged() -> GameStack {
        let mut data = StackData::default();
        data.custom_name = Some(Tag::String("Excalibur".into()));
        data.enchantments = vec![("minecraft:sharpness".into(), 5)];
        GameStack {
            item: "minecraft:diamond_sword".into(),
            count: 1,
            damage: 37,
            extra: Some(Box::new(data)),
        }
    }

    fn set_guest_slot(game: &mut ServerGame<'_>, index: usize, stack: GameStack) {
        let updated = game.server.lan.as_mut().and_then(|host| {
            host.hub.guests.update_connection(12, |guest| {
                guest.inventory[index] = Some(stack);
            })
        });
        assert!(updated.is_some(), "fixture guest 12 must exist");
    }

    fn guest_slot(game: &ServerGame<'_>, index: usize) -> Option<GameStack> {
        game.server
            .lan
            .as_ref()
            .and_then(|host| host.hub.guest(12))
            .and_then(|guest| guest.inventory.get(index).cloned().flatten())
    }

    #[test]
    fn untouched_slot_keeps_damage_and_extra() {
        with_guests(|game| {
            let original = enchanted_named_damaged();
            set_guest_slot(game, 0, original.clone());
            set_guest_slot(game, 1, GameStack::new("minecraft:stone", 4));
            {
                let mut player = LivePlayer::enter(game, PlayerId::new(12)).expect("live player");
                let mut other = player
                    .inventory()
                    .get(1)
                    .expect("slot read")
                    .expect("slot 1")
                    .clone();
                other.amount = 9;
                player
                    .inventory_mut()
                    .set(1, Some(other))
                    .expect("slot 1 write");
            }
            assert_eq!(guest_slot(game, 0), Some(original));
            assert_eq!(guest_slot(game, 1).map(|stack| stack.count), Some(9));
        });
    }

    #[test]
    fn mutating_a_damaged_stack_keeps_extra() {
        with_guests(|game| {
            let original = enchanted_named_damaged();
            set_guest_slot(game, 0, original.clone());
            {
                let mut player = LivePlayer::enter(game, PlayerId::new(12)).expect("live player");
                let mut stack = player
                    .inventory()
                    .get(0)
                    .expect("slot read")
                    .expect("slot 0")
                    .clone();
                stack.amount = 3;
                player
                    .inventory_mut()
                    .set(0, Some(stack))
                    .expect("slot 0 write");
            }
            let after = guest_slot(game, 0).expect("slot 0");
            assert_eq!(after.count, 3);
            assert_eq!(after.damage, original.damage);
            assert_eq!(after.extra, original.extra);
        });
    }

    #[test]
    fn unsupported_component_change_warns() {
        with_guests(|game| {
            set_guest_slot(game, 0, enchanted_named_damaged());
            reset_unsupported_component_write_count();
            {
                let mut player = LivePlayer::enter(game, PlayerId::new(12)).expect("live player");
                let mut stack = player
                    .inventory()
                    .get(0)
                    .expect("slot read")
                    .expect("slot 0")
                    .clone();
                stack.components.custom_name = Some(Component::text("Renamed"));
                player
                    .inventory_mut()
                    .set(0, Some(stack))
                    .expect("slot 0 write");
            }
            assert!(
                unsupported_component_write_count() >= 1,
                "an unsupported component change must be diagnosed"
            );
        });
    }

    #[test]
    fn component_value_matches_minecraft_wire_json() {
        let component = Component::text("hello");
        let expected = serde_json::from_str::<serde_json::Value>(
            &sunrise_plugin_sdk::component_json::to_mc_json(&component),
        )
        .expect("to_mc_json emits valid JSON");
        assert_eq!(component_value(&component), expected);
        assert_eq!(
            component_nbt(&component_value(&component)),
            component_nbt(&expected)
        );
        assert_eq!(component_value(&component)["text"], "hello");
        assert!(component_value(&component).get("content").is_none());
    }

    #[test]
    fn pdc_writes_read_back_and_flush_on_drop() {
        with_guests(|game| {
            let key = NamespacedKey::minecraft("l3_probe").expect("valid key");
            {
                let mut player = LivePlayer::enter(game, PlayerId::new(12)).expect("live player");
                player.pdc_mut().set(key.clone(), PdcValue::Int(41));
                assert_eq!(player.pdc().get_i32(&key), Some(41));
            }

            let mut host = SunrisePluginHost::new();
            let mut reread = None;
            host.with_live_server(game, |live| {
                assert!(live.with_player(PlayerId::new(12), &mut |player| {
                    reread = player.pdc().get_i32(&key);
                }));
            });
            assert_eq!(reread, Some(41), "a PDC key must survive the next view");
        });
    }
}
